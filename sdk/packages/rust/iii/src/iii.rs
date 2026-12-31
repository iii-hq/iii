// Main JSON single-frame threshold: 16 MiB (16,777,216 bytes).
pub(crate) const MAX_JSON_FRAME_BYTES: usize = 16 * 1024 * 1024;
// Main JSON inbound and outbound message limit: 64 MiB (67,108,864 bytes).
const MAX_JSON_MESSAGE_BYTES: usize = 64 * 1024 * 1024;
/// Time after the socket opens before a missing engine hello is logged. The
/// same in every SDK.
const HELLO_WARN_AFTER: Duration = Duration::from_secs(10);
// Payload bytes in each outbound fragment above the single-frame threshold.
const JSON_FRAGMENT_BYTES: usize = 1024 * 1024;

#[cfg(test)]
mod json_size_tests {
    use futures_util::SinkExt;

    use super::*;
    use crate::payload_function_ref::marked_schema;

    #[tokio::test]
    async fn local_rejection_preserves_result_fallback_and_following_messages() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
            let first = ws.next().await.unwrap().unwrap();
            let second = ws.next().await.unwrap().unwrap();
            (first, second)
        });
        let (stream, _) = transport::connect(format!("ws://{address}"), None)
            .await
            .unwrap();
        let (mut tx, _rx) = transport::split(stream);
        let sdk = IIIClient::new("ws://127.0.0.1:0");
        let rejected = IIIClient::prepare_envelope(&invocation("x".repeat(MAX_JSON_MESSAGE_BYTES)))
            .unwrap_err();
        assert_eq!(
            rejected.invocation_error().unwrap().code,
            "payload_too_large"
        );
        let mut queue = vec![
            IIIClient::prepare_envelope(&Message::InvocationResult {
                invocation_id: Uuid::nil(),
                function_id: "f".into(),
                result: Some(Value::String("x".repeat(MAX_JSON_MESSAGE_BYTES))),
                error: None,
                traceparent: None,
                baggage: None,
                matched: None,
                delivered: false,
            })
            .unwrap(),
            IIIClient::prepare_envelope(&Message::Pong).unwrap(),
        ];
        sdk.flush_queue(&mut tx, &mut queue).await.unwrap();
        assert!(queue.is_empty());
        let (first, second) = server.await.unwrap();
        let parsed: Value = serde_json::from_str(first.to_text().unwrap()).unwrap();
        assert_eq!(parsed["error"]["code"], "payload_too_large");
        assert_eq!(second.to_text().unwrap(), "{\"type\":\"pong\"}");
    }

    #[tokio::test]
    async fn local_argument_rejection_clears_pending_before_connection() {
        let sdk = IIIClient::new("ws://127.0.0.1:0");
        let error = sdk
            .call(crate::protocol::CallRequest {
                function_id: "size::echo".into(),
                payload: Value::String("x".repeat(MAX_JSON_MESSAGE_BYTES)),
                action: None,
                timeout_ms: Some(100),
            })
            .await
            .unwrap_err();
        assert_eq!(error.invocation_error().unwrap().code, "payload_too_large");
        assert!(sdk.inner.pending.lock_or_recover().is_empty());
    }

    #[test]
    fn rejected_function_handle_cannot_unregister_an_accepted_owner() {
        let sdk = IIIClient::new("ws://127.0.0.1:0");
        sdk.inner.running.store(true, Ordering::SeqCst);
        // registrations go out after the engine's hello
        sdk.handle_message(r#"{"type":"workerregistered","worker_id":"w","features":[]}"#)
            .unwrap();
        let handler: PayloadHandler =
            Arc::new(|_, _| Box::pin(async { Ok(Payload::Tree(Value::Null)) }));
        sdk.register_function_inner(
            RegisterFunctionMessage::with_id("size::handler".into()),
            Some(handler.clone()),
        );
        let mut receiver = sdk.inner.receiver.lock_or_recover().take().unwrap();
        assert!(matches!(receiver.try_recv(), Ok(Outbound::Message(_))));
        let rejected = sdk.register_function_inner(
            RegisterFunctionMessage::with_id("size::handler".into())
                .with_description("x".repeat(MAX_JSON_MESSAGE_BYTES)),
            None,
        );
        rejected.unregister();
        let functions = sdk.inner.functions.lock_or_recover();
        let accepted = &functions["size::handler"];
        assert!(Arc::ptr_eq(accepted.handler.as_ref().unwrap(), &handler));
        assert!(accepted.message.description.is_none());
        assert!(receiver.try_recv().is_err());
        drop(functions);
        sdk.register_function_inner(
            RegisterFunctionMessage::with_id("size::following".into()),
            None,
        );
        assert!(matches!(receiver.try_recv(), Ok(Outbound::Message(_))));
    }

    #[test]
    fn oversized_registrations_are_neither_retained_nor_enqueued() {
        let sdk = IIIClient::new("ws://127.0.0.1:0");
        sdk.inner.running.store(true, Ordering::SeqCst);
        let rejected = sdk.register_function_inner(
            RegisterFunctionMessage::with_id("size::rejected".into())
                .with_description("x".repeat(MAX_JSON_MESSAGE_BYTES)),
            None,
        );
        rejected.unregister();
        assert!(sdk.inner.functions.lock_or_recover().is_empty());
        assert!(
            sdk.inner
                .receiver
                .lock_or_recover()
                .as_mut()
                .unwrap()
                .try_recv()
                .is_err()
        );
    }

    #[test]
    fn a_registration_without_room_for_its_publication_id_is_refused() {
        let sdk = IIIClient::new("ws://127.0.0.1:0");
        sdk.inner.running.store(true, Ordering::SeqCst);
        let described = |n: usize| {
            RegisterFunctionMessage::with_id("size::tagged".into()).with_description("x".repeat(n))
        };
        let base = serde_json::to_string(&described(0).to_message())
            .unwrap()
            .len();
        // 10 bytes under the limit without the id
        let message = described(MAX_JSON_MESSAGE_BYTES - 10 - base);
        assert!(IIIClient::prepare_envelope(&message.to_message()).is_ok());
        sdk.register_function_inner(message, None);
        assert!(sdk.inner.functions.lock_or_recover().is_empty());
    }

    #[tokio::test]
    async fn a_published_policy_call_cannot_enter_the_queue_after_shutdown() {
        let sdk = IIIClient::new("ws://127.0.0.1:0");
        sdk.inner.running.store(true, Ordering::SeqCst);
        // this connection's hello was read: the registration is queued
        sdk.inner
            .hello_epoch
            .store(sdk.connection_epoch(), Ordering::SeqCst);
        let registration = sdk.register_function(
            "size::echo",
            RegisterFunction::new(|input: Value| Ok(input)).request_format(marked_schema()),
        );
        let epoch = sdk.connection_epoch();
        registration.state.mark_sent(epoch);
        registration
            .state
            .set_policy_reply(Some((epoch, Ok((Uuid::nil(), "size::echo".into())))));
        sdk.shutdown_async().await;
        let mut receiver = sdk.inner.receiver.lock_or_recover().take().unwrap();
        assert!(matches!(receiver.try_recv(), Ok(Outbound::Message(_))));
        assert!(matches!(receiver.try_recv(), Ok(Outbound::Shutdown)));
        let mut message = invocation(String::new());
        if let Message::InvokeFunction {
            invocation_id,
            action,
            ..
        } = &mut message
        {
            *invocation_id = None;
            *action = Some(CallAction::Void);
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        assert!(matches!(
            sdk.send_message_for_call(
                message,
                Some(PolicyPublication {
                    token: Uuid::nil(),
                    entry: registration.state,
                    epoch,
                    void_receipt: None
                }),
                Some(deadline)
            ),
            Err(Error::NotConnected)
        ));
        assert!(receiver.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_queued_call_is_not_written_after_its_caller_gave_up() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let peer = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
            ws.next().await.unwrap().unwrap()
        });
        let (stream, _) = transport::connect(format!("ws://{address}"), None)
            .await
            .unwrap();
        let (mut writer, _) = transport::split(stream);
        let sdk = IIIClient::new("ws://127.0.0.1:0");
        sdk.inner.running.store(true, Ordering::SeqCst);
        // the caller is dropped while its call waits in the queue
        let call = sdk.call(
            crate::protocol::CallRequest::new("cancelled", Value::Null)
                .dispatch(Dispatch::Remote)
                .timeout(Duration::from_secs(30)),
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(100), call)
                .await
                .is_err()
        );
        let Outbound::Message(queued) = sdk
            .inner
            .receiver
            .lock_or_recover()
            .as_mut()
            .unwrap()
            .try_recv()
            .unwrap()
        else {
            panic!("missing queued call")
        };
        sdk.send_ws(&mut writer, &queued).await.unwrap();
        let pong = IIIClient::prepare_envelope(&Message::Pong).unwrap();
        sdk.send_ws(&mut writer, &pong).await.unwrap();
        let frame = tokio::time::timeout(Duration::from_secs(2), peer)
            .await
            .unwrap()
            .unwrap();
        let frame: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
        assert_eq!(frame["type"], "pong", "the cancelled call was written");
    }

    #[tokio::test(start_paused = true)]
    #[tracing_test::traced_test]
    async fn a_missing_engine_hello_is_logged_after_ten_seconds() {
        let sdk = IIIClient::new("ws://127.0.0.1:0");
        sdk.inner.running.store(true, Ordering::SeqCst);
        sdk.warn_if_no_hello();
        tokio::time::sleep(Duration::from_secs(9)).await;
        assert!(!logs_contain("sent no WorkerRegistered"));
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(logs_contain("sent no WorkerRegistered"));
    }

    #[tokio::test(start_paused = true)]
    #[tracing_test::traced_test]
    async fn an_engine_hello_that_arrives_is_not_warned_about() {
        let sdk = IIIClient::new("ws://127.0.0.1:0");
        sdk.inner.running.store(true, Ordering::SeqCst);
        sdk.warn_if_no_hello();
        sdk.inner
            .hello_epoch
            .store(sdk.connection_epoch(), Ordering::SeqCst);
        tokio::time::sleep(Duration::from_secs(20)).await;
        assert!(!logs_contain("sent no WorkerRegistered"));
    }

    #[tokio::test]
    async fn accepted_ordinary_void_is_written_after_its_caller_deadline() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let peer = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
            ws.next().await.unwrap().unwrap()
        });
        let (stream, _) = transport::connect(format!("ws://{address}"), None)
            .await
            .unwrap();
        let (mut writer, _) = transport::split(stream);
        let sdk = IIIClient::new("ws://127.0.0.1:0");
        sdk.inner.running.store(true, Ordering::SeqCst);
        tokio::time::pause();
        sdk.call(
            crate::protocol::CallRequest::new("ordinary", Value::Null)
                .dispatch(Dispatch::Remote)
                .action(CallAction::Void)
                .timeout(Duration::from_secs(1)),
        )
        .await
        .unwrap();
        tokio::time::advance(Duration::from_secs(2)).await;
        tokio::time::resume();
        let Outbound::Message(queued) = sdk
            .inner
            .receiver
            .lock_or_recover()
            .as_mut()
            .unwrap()
            .try_recv()
            .unwrap()
        else {
            panic!("missing accepted call")
        };
        sdk.send_ws(&mut writer, &queued).await.unwrap();
        let frame = tokio::time::timeout(Duration::from_secs(2), peer)
            .await
            .unwrap()
            .unwrap();
        let frame: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
        assert_eq!(frame["function_id"], "ordinary");
        assert!(frame.get("invocation_id").is_none());
        assert!(frame.get("publication_id").is_none());
    }

    #[tokio::test]
    async fn shutdown_drain_resolves_queued_policy_void_with_not_connected() {
        let sdk = IIIClient::new("ws://127.0.0.1:0");
        sdk.inner.running.store(true, Ordering::SeqCst);
        sdk.inner
            .engine_features
            .store(ENGINE_WITH_OBSERVE, Ordering::SeqCst);
        sdk.inner
            .engine_function_policy
            .store(true, Ordering::Release);
        sdk.set_connection_state(IIIConnectionState::Connected);
        let r = sdk.register_function(
            "pending",
            RegisterFunction::new(Ok::<Value, Error>).request_format(marked_schema()),
        );
        let epoch = sdk.connection_epoch();
        r.state.mark_sent(epoch);
        r.state
            .set_policy_reply(Some((epoch, Ok((Uuid::new_v4(), r.id.clone())))));
        let call = sdk.call(
            crate::protocol::CallRequest::new("pending", Value::Null)
                .dispatch(Dispatch::Remote)
                .action(CallAction::Void),
        );
        tokio::pin!(call);
        assert!(futures_util::poll!(&mut call).is_pending());
        assert_eq!(sdk.inner.pending.lock_or_recover().len(), 1);
        sdk.shutdown_async().await;
        let mut rx = sdk.inner.receiver.lock_or_recover().take().unwrap();
        sdk.abandon_reports(&mut Vec::new(), &mut Vec::new(), &mut rx);
        assert!(matches!(
            futures_util::poll!(&mut call),
            std::task::Poll::Ready(Err(Error::NotConnected))
        ));
    }

    #[tokio::test]
    async fn queued_policy_void_reports_removal_or_socket_change_without_writing() {
        for disconnected in [false, true] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (socket, _) = listener.accept().await.unwrap();
                let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
                ws.next().await.unwrap().unwrap()
            });
            let (stream, _) = transport::connect(format!("ws://{address}"), None)
                .await
                .unwrap();
            let (mut writer, _reader) = transport::split(stream);
            let sdk = IIIClient::new("ws://127.0.0.1:0");
            sdk.next_connection_epoch(None);
            sdk.inner.running.store(true, Ordering::SeqCst);
            sdk.inner
                .engine_features
                .store(ENGINE_WITH_OBSERVE, Ordering::SeqCst);
            sdk.inner
                .engine_function_policy
                .store(true, Ordering::Release);
            sdk.set_connection_state(IIIConnectionState::Connected);
            sdk.inner
                .hello_epoch
                .store(sdk.connection_epoch(), Ordering::SeqCst);
            let registration = sdk.register_function(
                "size::echo",
                RegisterFunction::new(Ok::<Value, Error>).request_format(marked_schema()),
            );
            let epoch = sdk.connection_epoch();
            registration.state.mark_sent(epoch);
            registration
                .state
                .set_policy_reply(Some((epoch, Ok((Uuid::nil(), "size::echo".into())))));
            let mut receiver = sdk.inner.receiver.lock_or_recover().take().unwrap();
            assert!(matches!(receiver.try_recv(), Ok(Outbound::Message(_))));

            let call = sdk.call(
                crate::protocol::CallRequest::new("size::echo", Value::Null)
                    .dispatch(Dispatch::Remote)
                    .action(CallAction::Void),
            );
            tokio::pin!(call);
            assert!(futures_util::poll!(&mut call).is_pending());
            let Outbound::Message(queued) = receiver.try_recv().unwrap() else {
                panic!("the accepted call should be queued");
            };
            if disconnected {
                sdk.next_connection_epoch(None);
            } else {
                registration.unregister();
            }
            sdk.send_ws(&mut writer, &queued).await.unwrap();
            let error = tokio::time::timeout(Duration::from_secs(2), call)
                .await
                .unwrap()
                .unwrap_err();
            if disconnected {
                assert!(matches!(error, Error::NotConnected));
            } else {
                assert_eq!(error.code(), Some("function_not_found"));
            }
            assert!(sdk.inner.pending.lock_or_recover().is_empty());
            sdk.send_ws(
                &mut writer,
                &IIIClient::prepare_envelope(&Message::Pong).unwrap(),
            )
            .await
            .unwrap();
            let frame = tokio::time::timeout(Duration::from_secs(2), server)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(frame.to_text().unwrap(), r#"{"type":"pong"}"#);
            sdk.shutdown_async().await;
        }
    }

    fn invocation(data: String) -> Message {
        Message::InvokeFunction {
            publication_id: None,
            fx_context: None,
            invocation_id: Some(Uuid::nil()),
            function_id: "size::echo".into(),
            data: Value::String(data),
            traceparent: None,
            baggage: None,
            action: None,
            metadata: None,
            namespace: None,
            caller: None,
            observe_depth: None,
            activation: None,
        }
    }

    fn envelope_with_size(size: usize) -> PreparedEnvelope {
        let overhead = serde_json::to_string(&invocation(String::new()))
            .unwrap()
            .len();
        IIIClient::prepare_envelope(&invocation("x".repeat(size - overhead))).unwrap()
    }

    fn assert_frame_classification(envelope: &PreparedEnvelope, expected_size: usize) {
        assert_eq!(envelope.payload.len(), expected_size);
        let frames = outbound_ws_frames(&envelope.payload);
        if expected_size <= MAX_JSON_FRAME_BYTES {
            assert_eq!(frames.len(), 1);
            assert!(matches!(frames[0], WsMessage::Text(_)));
            return;
        }

        let expected_count = expected_size.div_ceil(JSON_FRAGMENT_BYTES);
        assert_eq!(frames.len(), expected_count);
        for (index, frame) in frames.iter().enumerate() {
            let WsMessage::Frame(frame) = frame else {
                panic!("expected a fragmented WebSocket frame");
            };
            let is_first = index == 0;
            let is_final = index + 1 == expected_count;
            let opcode = if is_first { Data::Text } else { Data::Continue };
            assert_eq!(frame.header().opcode, OpCode::Data(opcode));
            assert_eq!(frame.header().is_final, is_final);
            let expected_payload = if is_final {
                expected_size - index * JSON_FRAGMENT_BYTES
            } else {
                JSON_FRAGMENT_BYTES
            };
            assert_eq!(frame.payload().len(), expected_payload);
        }
    }

    #[test]
    fn complete_utf8_envelope_has_inclusive_single_frame_and_message_boundaries() {
        for size in [
            MAX_JSON_FRAME_BYTES - 1,
            MAX_JSON_FRAME_BYTES,
            MAX_JSON_FRAME_BYTES + 1,
            40 * 1024 * 1024,
            MAX_JSON_MESSAGE_BYTES,
        ] {
            let envelope = envelope_with_size(size);
            assert_frame_classification(&envelope, size);
        }

        let overhead = serde_json::to_string(&invocation(String::new()))
            .unwrap()
            .len();
        let message = invocation("x".repeat(MAX_JSON_MESSAGE_BYTES + 1 - overhead));
        let error = IIIClient::prepare_envelope(&message).unwrap_err();
        let size = MAX_JSON_MESSAGE_BYTES + 1;
        assert_eq!(
            error.invocation_error().unwrap().message,
            format!(
                "Serialized JSON envelope is {size} bytes; limit is {MAX_JSON_MESSAGE_BYTES} bytes. Use streams for larger payloads: https://iii.dev/docs/creating-workers/streaming#payload-size"
            )
        );
    }

    #[test]
    fn unicode_is_counted_as_serialized_utf8_and_fragments_may_split_codepoints() {
        let input = "😀é\n\"\\\\".repeat(1_500_000);
        assert!(input.chars().count() < MAX_JSON_FRAME_BYTES);
        let envelope = IIIClient::prepare_envelope(&invocation(input)).unwrap();
        assert!(envelope.payload.len() > MAX_JSON_FRAME_BYTES);
        assert!(envelope.payload.len() <= MAX_JSON_MESSAGE_BYTES);

        let mut message = invocation("😀".repeat(5_000_000));
        for _ in 0..4 {
            let serialized = serde_json::to_string(&message).unwrap();
            if !serialized.is_char_boundary(JSON_FRAGMENT_BYTES) {
                break;
            }
            if let Message::InvokeFunction { function_id, .. } = &mut message {
                function_id.push('x');
            }
        }
        let serialized = serde_json::to_string(&message).unwrap();
        assert!(!serialized.is_char_boundary(JSON_FRAGMENT_BYTES));
        let envelope = IIIClient::prepare_envelope(&message).unwrap();
        let frames = outbound_ws_frames(&envelope.payload);
        let payloads: Vec<_> = frames
            .iter()
            .map(|frame| match frame {
                WsMessage::Frame(frame) => frame.payload(),
                _ => panic!("expected a fragmented data frame"),
            })
            .collect();
        assert!(std::str::from_utf8(payloads[0]).is_err());
        let reassembled: Vec<u8> = payloads.into_iter().flatten().copied().collect();
        assert_eq!(reassembled, serialized.as_bytes());
        let decoded: Message = serde_json::from_slice(&reassembled).unwrap();
        assert!(matches!(decoded, Message::InvokeFunction { .. }));
    }

    #[test]
    fn multibyte_envelope_over_message_limit_is_rejected_by_utf8_byte_count() {
        let message = invocation("😀".repeat(17_000_000));
        let serialized = serde_json::to_string(&message).unwrap();
        let character_count = serialized.chars().count();
        let byte_count = serialized.len();

        assert!(character_count < MAX_JSON_MESSAGE_BYTES);
        assert!(byte_count > MAX_JSON_MESSAGE_BYTES);
        assert_eq!(character_count, 17_000_117);
        assert_eq!(byte_count, 68_000_117);

        let error = IIIClient::prepare_envelope(&message).unwrap_err();
        assert_eq!(error.invocation_error().unwrap().code, "payload_too_large");
        assert_eq!(
            error.invocation_error().unwrap().message,
            format!(
                "Serialized JSON envelope is {byte_count} bytes; limit is {MAX_JSON_MESSAGE_BYTES} bytes. Use streams for larger payloads: https://iii.dev/docs/creating-workers/streaming#payload-size"
            )
        );
    }

    #[test]
    fn escaped_utf8_below_message_limit_is_rejected_after_json_expansion() {
        let input = String::from_utf8(vec![0; 11_200_000]).unwrap();
        let raw_bytes = input.len();
        let message = invocation(input);
        let serialized = serde_json::to_string(&message).unwrap();
        let envelope_bytes = serialized.len();

        assert!(raw_bytes < MAX_JSON_MESSAGE_BYTES);
        assert!(envelope_bytes > MAX_JSON_MESSAGE_BYTES);
        assert!(
            envelope_bytes >= 6 * raw_bytes,
            "NUL escaping should expand each raw byte to a six-byte JSON escape"
        );

        let error = IIIClient::prepare_envelope(&message).unwrap_err();
        assert_eq!(error.invocation_error().unwrap().code, "payload_too_large");
        assert_eq!(
            error.invocation_error().unwrap().message,
            format!(
                "Serialized JSON envelope is {envelope_bytes} bytes; limit is {MAX_JSON_MESSAGE_BYTES} bytes. Use streams for larger payloads: https://iii.dev/docs/creating-workers/streaming#payload-size"
            )
        );
    }

    #[tokio::test]
    async fn fragmented_envelopes_reassemble_under_engine_frame_limits() {
        use tokio_tungstenite::accept_async_with_config;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let config = WebSocketConfig::default()
                .max_frame_size(Some(MAX_JSON_FRAME_BYTES))
                .max_message_size(Some(MAX_JSON_MESSAGE_BYTES));
            let mut ws = accept_async_with_config(socket, Some(config))
                .await
                .unwrap();
            for expected_size in [
                MAX_JSON_FRAME_BYTES,
                MAX_JSON_FRAME_BYTES + 1,
                40 * 1024 * 1024,
                MAX_JSON_MESSAGE_BYTES,
            ] {
                let frame = ws.next().await.unwrap().unwrap();
                let text = frame.into_text().unwrap();
                assert_eq!(text.len(), expected_size);
                assert!(text.starts_with("{\"type\":\"invokefunction\""));
                assert!(text.ends_with('}'));
            }
            let frame = ws.next().await.unwrap().unwrap();
            let text = frame.into_text().unwrap();
            let parsed: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(parsed["data"].as_str().unwrap().chars().count(), 4_200_000);
            ws.send(WsMessage::Ping(Bytes::new())).await.unwrap();
            assert!(matches!(
                ws.next().await.unwrap().unwrap(),
                WsMessage::Pong(_)
            ));
        });

        let (stream, _) = transport::connect(format!("ws://{address}"), None)
            .await
            .unwrap();
        let (mut tx, mut rx) = transport::split(stream);
        let sdk = IIIClient::new("ws://127.0.0.1:0");
        for size in [
            MAX_JSON_FRAME_BYTES,
            MAX_JSON_FRAME_BYTES + 1,
            40 * 1024 * 1024,
            MAX_JSON_MESSAGE_BYTES,
        ] {
            sdk.send_ws(&mut tx, &envelope_with_size(size))
                .await
                .unwrap();
        }
        let mut unicode = invocation("😀".repeat(4_200_000));
        for _ in 0..4 {
            let serialized = serde_json::to_string(&unicode).unwrap();
            if !serialized.is_char_boundary(JSON_FRAGMENT_BYTES) {
                break;
            }
            if let Message::InvokeFunction { function_id, .. } = &mut unicode {
                function_id.push('x');
            }
        }
        sdk.send_ws(&mut tx, &IIIClient::prepare_envelope(&unicode).unwrap())
            .await
            .unwrap();
        assert!(matches!(
            rx.next().await.unwrap().unwrap(),
            WsMessage::Ping(_)
        ));
        tx.send(WsMessage::Pong(Bytes::new())).await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn concurrent_callers_cannot_interleave_fragments_and_connection_stays_open() {
        use tokio_tungstenite::accept_async_with_config;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (ping_tx, ping_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let config = WebSocketConfig::default()
                .max_frame_size(Some(MAX_JSON_FRAME_BYTES))
                .max_message_size(Some(MAX_JSON_MESSAGE_BYTES));
            let mut ws = accept_async_with_config(socket, Some(config))
                .await
                .unwrap();
            let mut received = HashSet::new();
            while received.len() < 3 {
                let frame = ws.next().await.unwrap().unwrap();
                let WsMessage::Text(text) = frame else {
                    continue;
                };
                let parsed: Value = serde_json::from_str(&text).unwrap();
                let Some(function_id) = parsed["function_id"].as_str() else {
                    continue;
                };
                if function_id.starts_with("size::concurrent_") {
                    assert_eq!(
                        parsed["data"].as_str().unwrap().len(),
                        MAX_JSON_FRAME_BYTES + 1
                    );
                    received.insert(function_id.to_owned());
                }
            }
            assert_eq!(received.len(), 3);
            ws.send(WsMessage::Ping(Bytes::new())).await.unwrap();
            let _ = ping_tx.send(());
            loop {
                let frame = ws.next().await.unwrap().unwrap();
                let WsMessage::Text(text) = frame else {
                    continue;
                };
                let parsed: Value = serde_json::from_str(&text).unwrap();
                if parsed["function_id"] == "size::after" {
                    break;
                }
            }
        });

        let sdk = IIIClient::new(&format!("ws://{address}"));
        sdk.connect();
        tokio::time::timeout(Duration::from_secs(10), async {
            while sdk.get_connection_state() != IIIConnectionState::Connected {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("client should connect to the in-process engine");

        let mut callers = Vec::new();
        for index in 0..3 {
            let sdk = sdk.clone();
            callers.push(tokio::task::spawn_blocking(move || {
                let mut message = invocation("x".repeat(MAX_JSON_FRAME_BYTES + 1));
                if let Message::InvokeFunction { function_id, .. } = &mut message {
                    *function_id = format!("size::concurrent_{index}");
                }
                sdk.send_message(message).unwrap();
            }));
        }
        for caller in callers {
            caller.await.unwrap();
        }
        tokio::time::timeout(Duration::from_secs(20), ping_rx)
            .await
            .expect("server should receive whole fragmented messages before ping")
            .unwrap();
        let mut after = invocation("after".to_owned());
        if let Message::InvokeFunction { function_id, .. } = &mut after {
            *function_id = "size::after".into();
        }
        sdk.send_message(after).unwrap();
        tokio::time::timeout(Duration::from_secs(10), server)
            .await
            .expect("connection should remain open after fragmented messages")
            .unwrap();
        sdk.shutdown_async().await;
    }

    /// An answer too large to send, as an engine with `observe.v2`
    /// (`observes_v2`) or one without it gets it.
    fn oversized(
        matched: Option<Vec<String>>,
        delivered: bool,
        observes_v2: bool,
    ) -> (usize, String) {
        let message = Message::InvocationResult {
            invocation_id: Uuid::nil(),
            function_id: "size::echo".into(),
            result: Some(Value::String("x".repeat(MAX_JSON_MESSAGE_BYTES))),
            error: None,
            traceparent: None,
            baggage: Some("secret".repeat(1000)),
            matched,
            delivered,
        };
        let size = serde_json::to_string(&message).unwrap().len();
        let envelope =
            IIIClient::prepare_envelope_with_budget(&message, None, observes_v2).unwrap();
        (size, envelope.payload.to_string())
    }

    #[test]
    fn result_fallback_preserves_correlation_and_discards_large_context() {
        let (size, payload) = oversized(Some(vec!["o".to_string()]), false, true);
        let parsed: Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(parsed["invocation_id"], Uuid::nil().to_string());
        assert_eq!(parsed["error"]["code"], "payload_too_large");
        assert_eq!(
            parsed["error"]["message"],
            format!(
                "Serialized JSON envelope is {size} bytes; limit is {MAX_JSON_MESSAGE_BYTES} bytes. Use streams for larger payloads: https://iii.dev/docs/creating-workers/streaming#payload-size"
            )
        );
        assert!(parsed.get("result").is_none());
        assert!(!payload.contains("secret"));
    }

    /// The error answer that replaces one too large to send is not the
    /// handler's outcome: to an engine with `observe.v2` it activates no
    /// observer, whatever the function's hooks (`matched: []`, or
    /// `delivered` for a call the deliver hook delivered), and an engine
    /// without it gets the bare error.
    #[test]
    fn result_fallback_activates_no_observer() {
        let fields = |payload: &str| {
            let parsed: Value = serde_json::from_str(payload).unwrap();
            assert_eq!(parsed["error"]["code"], "payload_too_large");
            (
                parsed.get("matched").cloned(),
                parsed.get("delivered").cloned(),
            )
        };
        let none = Some(serde_json::json!([]));
        for (matched, delivered, observes_v2, expected) in [
            // no hooks: the engine would evaluate every observer
            (None, false, true, (none.clone(), None)),
            // a match hook's observers
            (
                Some(vec!["o".to_string()]),
                false,
                true,
                (none.clone(), None),
            ),
            (Some(Vec::new()), false, true, (none, None)),
            // the deliver hook delivered it
            (None, true, true, (None, Some(Value::Bool(true)))),
            // an engine without `observe.v2`
            (None, false, false, (None, None)),
        ] {
            let (_, payload) = oversized(matched.clone(), delivered, observes_v2);
            assert_eq!(
                fields(&payload),
                expected,
                "matched {matched:?} delivered {delivered} observe.v2 {observes_v2}"
            );
        }
    }

    #[test]
    fn explicit_receive_capacity_is_bounded() {
        let config = IIIClient::receive_config();
        assert_eq!(config.max_frame_size, Some(67_108_864));
        assert_eq!(config.max_message_size, Some(67_108_864));
    }
}

use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};

/// Extension trait for Mutex that recovers from poisoning instead of panicking.
/// This is safe when the protected data is still valid after a panic in another thread.
pub(crate) trait MutexExt<T> {
    fn lock_or_recover(&self) -> MutexGuard<'_, T>;
}

impl<T> MutexExt<T> for Mutex<T> {
    fn lock_or_recover(&self) -> MutexGuard<'_, T> {
        self.lock().unwrap_or_else(|e| e.into_inner())
    }
}

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::{
    sync::{Notify, mpsc, oneshot},
    time::{Instant, interval, sleep, sleep_until},
};
use tokio_tungstenite::tungstenite::{
    Bytes, Message as WsMessage, Utf8Bytes,
    protocol::{
        WebSocketConfig,
        frame::{
            Frame,
            coding::{Data, OpCode},
        },
    },
};
use uuid::Uuid;

const SDK_VERSION: &str = env!("CARGO_PKG_VERSION");

use iii_helpers::http::HttpInvocationConfig;

use arc_swap::ArcSwap;

use crate::{
    channels::{handshake_headers, handshake_request},
    context::{InvocationCtx, with_current},
    dispatch::{Hosted, Route, run_reporter},
    error::Error,
    hooks::{
        AddedHook, Call, DeliverHook, ErasedDeliverHook, HookStore, Match, Matcher, RemovedHook,
    },
    observable::{FunctionEntry, HookOp, Observer},
    observe::{NOT_SENT, ObserverEntry, ObserverReason},
    payload::{self, AnswerTail, Carrier, Payload, PayloadHandler},
    protocol::{
        Activation, CallAction, CallRequestWithMetadata, Caller, Dispatch, ErrorBody,
        FEATURE_FX_FUNCTION_POLICY_V1, FEATURE_OBSERVE_V1, FEATURE_OBSERVE_V2,
        FUNCTION_NAMESPACE_CONFLICT, Message, ObserverState, ParentCaller, RegisterFunctionMessage,
        SDK_FEATURES, WORKER_NAMESPACE_CONFLICT, observe_codes,
    },
    reporter::Reporter,
    transport::{self, SendError, WsConnectResult, WsTx},
    types::{RemoteFunctionData, RemoteFunctionHandlerWithMetadata, TracePayloads},
};

use iii_helpers::observability as telemetry;
use iii_helpers::observability::OtelConfig;

pub(crate) const DEFAULT_TIMEOUT_MS: u64 = 30_000;

/// The stack of the `iii-connection` thread, on which this worker's handlers,
/// observer hooks and calls run: 8 MiB, the main thread's stack on Linux and
/// macOS (a spawned thread gets 2 MiB by default).
const CONNECTION_THREAD_STACK: usize = 8 * 1024 * 1024;

/// Wall-clock milliseconds since the Unix epoch.
pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// `caller` as the `parent` of a call made from the handler it invoked; `None`
/// when it names nothing.
pub(crate) fn parent_of(caller: &Caller) -> Option<ParentCaller> {
    let parent = caller.strip();
    (parent != ParentCaller::default()).then_some(parent)
}

/// An invocation sent through the engine.
struct RemoteCall {
    pub function_id: String,
    pub payload: Value,
    pub action: Option<CallAction>,
    deadline: tokio::time::Instant,
    policy: Option<Arc<FunctionEntry>>,
    pub metadata: Option<Value>,
    pub namespace: Option<String>,
    pub caller: Option<Box<Caller>>,
    pub observe_depth: Option<u32>,
    pub activation: Option<Activation>,
}

type ObserveSupportFn = Arc<dyn Fn(bool) + Send + Sync>;

/// A listener of [`IIIClient::on_engine_supports_observe`].
struct SupportListener {
    id: u64,
    /// Cleared by `unsubscribe`: a call already queued does not start.
    active: Arc<AtomicBool>,
    /// The value it was last told (or found when added).
    heard: Option<bool>,
    call: ObserveSupportFn,
}

/// Listeners of the engine's observe support.
#[derive(Default)]
struct ObserveSupport {
    next_id: u64,
    listeners: Vec<SupportListener>,
}

impl ObserveSupport {
    /// Tells each listener `observe`; enqueued under the lock, so listeners
    /// hear changes in order.
    fn notify(listeners: Vec<(Arc<AtomicBool>, ObserveSupportFn)>, observe: bool) {
        crate::observe::deliver(Box::new(move || {
            for (active, listener) in listeners {
                if !active.load(Ordering::Acquire) {
                    continue;
                }
                // one listener's panic does not cost the others the change
                let call = std::panic::AssertUnwindSafe(|| listener(observe));
                if let Err(panic) = std::panic::catch_unwind(call) {
                    tracing::warn!(
                        "engine observe support listener panicked: {}",
                        crate::observable::panic_message(&panic)
                    );
                }
            }
        }));
    }
}

/// A listener added with [`IIIClient::on_engine_supports_observe`].
#[derive(Debug)]
pub struct ObserveSupportListener {
    support: std::sync::Weak<Mutex<ObserveSupport>>,
    id: u64,
    active: Arc<AtomicBool>,
}

impl ObserveSupportListener {
    /// Stops calling the listener: once this returns no call starts, queued
    /// ones included (a call already running finishes).
    pub fn unsubscribe(self) {
        self.active.store(false, Ordering::Release);
        if let Some(support) = self.support.upgrade() {
            support
                .lock_or_recover()
                .listeners
                .retain(|listener| listener.id != self.id);
        }
    }
}

/// What the engine said it supports, on the current connection.
const ENGINE_FEATURES_UNKNOWN: u8 = 0;
const ENGINE_WITHOUT_OBSERVE: u8 = 1;
/// `observe.v1` only: observers and host sync, the engine delivers routed
/// calls.
const ENGINE_WITH_OBSERVE: u8 = 2;
/// `observe.v2`: the engine evaluates the observers of routed calls, and the
/// host runs its functions' match and deliver hooks for them.
const ENGINE_WITH_OBSERVE_V2: u8 = 3;

/// [`IIIInner::hello_epoch`] before any hello was read.
const NO_HELLO: u64 = u64::MAX;

/// Observe messages (acks, unobserves) held at most across a reconnect, by
/// count and by bytes; the rest are dropped. Reports go back in the report
/// buffer instead, under its own bound.
const MAX_HELD_FRAMES: usize = 4096;
const MAX_HELD_BYTES: usize = 4 * 1024 * 1024;

/// Registration key prefix of `observe` frames.
const OBSERVER_KEY_PREFIX: &str = "observer:";

/// Worker information returned by `engine::workers::list`
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerInfo {
    pub id: String,
    pub name: Option<String>,
    pub runtime: Option<String>,
    pub version: Option<String>,
    pub os: Option<String>,
    pub ip_address: Option<String>,
    pub status: String,
    pub connected_at_ms: u64,
    pub function_count: usize,
    pub functions: Vec<String>,
    pub active_invocations: usize,
    #[serde(default)]
    pub isolation: Option<String>,
    #[serde(default)]
    pub namespace: Option<String>,
}

/// Function information returned by `engine::functions::list`
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FunctionInfo {
    pub function_id: String,
    pub description: Option<String>,
    pub request_format: Option<Value>,
    pub response_format: Option<Value>,
    pub metadata: Option<Value>,
    #[serde(default)]
    pub namespace: Option<String>,
    /// JSON Schema of the function's observer args, when it takes any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args_format: Option<Value>,
    /// Only its host may call it.
    #[serde(default)]
    pub private: bool,
    /// `false`: nobody may observe it.
    #[serde(default = "observable_default")]
    pub observable: bool,
    /// Observers of the function.
    #[serde(default)]
    pub observer_count: u64,
}

fn observable_default() -> bool {
    true
}

/// Worker metadata reported to the engine (language, framework, project).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct TelemetryOptions {
    /// Programming language of the worker.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    /// Name of the project this worker belongs to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_name: Option<String>,
    /// Framework name, if applicable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub framework: Option<String>,
}

/// Worker metadata for auto-registration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerMetadata {
    pub runtime: String,
    /// Version reported to the engine and shown by `engine::workers::list`.
    /// Defaults to this SDK's version and may be set to the worker's own: the
    /// engine sizes the messages it sends this worker by the
    /// `large-messages.v1` feature the SDK declares, not by this field.
    pub version: String,
    /// Worker name reported to the engine. In managed identity mode, a
    /// non-empty `III_WORKER_NAME` overrides this value when the client is
    /// created.
    pub name: String,
    pub os: String,
    /// One-line, human/LLM-readable summary of what this worker does.
    /// Surfaces in `engine::workers::list` / `engine::workers::info`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub telemetry: Option<TelemetryOptions>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub isolation: Option<String>,
    /// Namespace this worker belongs to, and therefore the one its calls and
    /// its observers resolve in unless they name another. Absent means
    /// the engine applies its default namespace. Managed clients also use
    /// `III_NAMESPACE` when no explicit namespace is present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
}

impl Default for WorkerMetadata {
    fn default() -> Self {
        let hostname = hostname::get()
            .map(|h| h.to_string_lossy().to_string())
            .unwrap_or_else(|_| "unknown".to_string());
        let pid = std::process::id();
        let os_info = format!(
            "{} {} ({})",
            std::env::consts::OS,
            std::env::consts::ARCH,
            std::env::consts::FAMILY
        );

        let language = std::env::var("LANG")
            .or_else(|_| std::env::var("LC_ALL"))
            .ok()
            .filter(|s| !s.is_empty())
            .map(|s| s.split('.').next().unwrap_or(&s).to_string());

        let project_name = detect_project_name(None);

        Self {
            runtime: "rust".to_string(),
            version: SDK_VERSION.to_string(),
            name: format!("{}:{}", hostname, pid),
            os: os_info,
            description: None,
            pid: Some(pid),
            telemetry: Some(TelemetryOptions {
                language,
                project_name,
                ..Default::default()
            }),
            isolation: std::env::var("III_ISOLATION")
                .ok()
                .filter(|s| !s.is_empty()),
            namespace: None,
        }
    }
}

/// Selects where a worker connection gets its engine identity.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum WorkerIdentityMode {
    /// Use the supervisor-managed `III_WORKER_NAME` and `III_NAMESPACE` values
    /// when present. This is the default for normal worker connections.
    #[default]
    Managed,
    /// Keep the name from [`WorkerMetadata`] and the namespace from explicit
    /// options or metadata. Process-wide identity environment variables are
    /// ignored. Use this for auxiliary connections created by one worker.
    Explicit,
}

fn worker_name_from_env() -> Option<String> {
    std::env::var("III_WORKER_NAME")
        .ok()
        .filter(|name| !name.is_empty())
}

fn apply_managed_identity_from_env(metadata: &mut WorkerMetadata) {
    if let Some(managed_name) = worker_name_from_env() {
        metadata.name = managed_name;
    }
    if metadata.namespace.is_none() {
        metadata.namespace = std::env::var("III_NAMESPACE")
            .ok()
            .filter(|namespace| !namespace.trim().is_empty());
    }
}

/// Resolve the effective worker namespace: an explicit `InitOptions.namespace`
/// wins, then the `III_NAMESPACE` env var, then `None` (the engine applies its
/// default namespace).
/// `namespace` option > `III_NAMESPACE` > `None` (the engine then applies its
/// `default` namespace).
///
/// A declared-but-blank namespace is refused rather than read as "no
/// namespace". The two mean opposite things: absent asks for the engine's
/// default, blank names a namespace and gives nothing to name it with. Read as
/// absent, the worker registers in `default`, and every call and observer it
/// makes now follows it there — a whole project quietly serving from the wrong
/// namespace, and the one thing an operator cannot see by reading the
/// declaration.
///
/// # Panics
///
/// When either source is present and holds only whitespace. This runs before
/// any connection, so it fails the worker at startup the way `iii compose`
/// refuses `--ns ""`, rather than producing a client that serves in a place
/// nobody asked for.
/// Refuses a namespace that was named and left blank, whatever named it.
///
/// Absent and blank ask for opposite things. Absent asks for the engine's
/// `default`; blank names a namespace and gives nothing to name it with. Read
/// as absent, the worker registers in `default`, and since a worker's calls and
/// observers follow its namespace, the whole project quietly serves from a place
/// its declaration never named.
///
/// Panics rather than returning an error: this is a mistake in the program
/// text, made once at construction, and there is nothing a caller could do with
/// a `Result` here except unwrap it.
pub(crate) fn reject_blank_namespace(declared: &str, source: &str) {
    if declared.trim().is_empty() {
        panic!(
            "namespace is empty: `{source}` was set to {declared:?}. \
             Give it a name, or leave it unset to register in `default`."
        );
    }
}

/// Why [`IIIClient::call`] refuses a call through an observer given metadata
/// (v2 §4.6, decision 53); the same message in every SDK.
pub(crate) const OBSERVER_CALL_METADATA: &str =
    "a call through an observer takes no metadata; its target receives the observer's metadata";

/// The namespace one call or one observer resolves in.
///
/// `None` inherits the worker's. `Some("")` is refused: a namespace named and
/// left blank asks for the opposite of what absent asks for, and the two are
/// only ever confused by accident -- `??`, `or_else` and `or` each disagree
/// about the empty string, which is how the SDKs ended up forwarding it,
/// coercing it and dropping it respectively.
///
/// An `Err` rather than a panic: unlike a namespace declared once in
/// `InitOptions`, a per-call one can come from data, and a caller can do
/// something with the error.
pub(crate) fn call_namespace(
    explicit: Option<String>,
    worker: Option<String>,
    source: &str,
) -> Result<Option<String>, Error> {
    match explicit {
        Some(declared) if declared.trim().is_empty() => Err(Error::Handler(format!(
            "namespace is empty: `{source}` was set to {declared:?}. Give it a name, or leave \
             it unset to stay in this worker's namespace."
        ))),
        Some(declared) => Ok(Some(declared)),
        None => Ok(worker),
    }
}

/// The namespace in which one function invocation resolves.
///
/// An explicit namespace always wins. Without one, engine-owned builtins
/// (`engine::*` and `configuration::*`) stay in `default`; all other calls
/// inherit the worker's namespace.
pub(crate) fn invocation_namespace(
    explicit: Option<String>,
    worker: Option<String>,
    function_id: &str,
    source: &str,
) -> Result<Option<String>, Error> {
    let is_implicit = explicit.is_none();
    let namespace = call_namespace(explicit, worker, source)?;

    if is_implicit
        && (function_id.starts_with("engine::") || function_id.starts_with("configuration::"))
    {
        Ok(Some("default".to_string()))
    } else {
        Ok(namespace)
    }
}

pub(crate) fn resolve_namespace(explicit: Option<String>) -> Option<String> {
    if let Some(declared) = explicit {
        reject_blank_namespace(&declared, "InitOptions.namespace");
        return Some(declared);
    }

    // III_NAMESPACE is left alone when blank. `FOO=` is how a shell says "not
    // set" -- `III_NAMESPACE=${NS}` with NS unset produces exactly that -- so
    // reading it as absent is what the caller meant, and absent is a namespace
    // a worker may legitimately have none of. Only the option is a mistake:
    // nobody writes a namespace parameter and passes nothing on purpose.
    std::env::var("III_NAMESPACE")
        .ok()
        .filter(|managed| !managed.trim().is_empty())
}

/// Returns a project identifier for telemetry, derived from the current
/// working directory. Reads `[package] name` from `Cargo.toml` if present at
/// `cwd`; otherwise falls back to the basename of `cwd`. Returns `None`
/// only when both signals are unavailable.
///
/// No directory walking, only inspects `cwd` itself, so the SDK never
/// reads files outside the user's explicit working directory.
pub(crate) fn detect_project_name(cwd: Option<std::path::PathBuf>) -> Option<String> {
    let cwd = cwd.or_else(|| std::env::current_dir().ok())?;

    let manifest = cwd.join("Cargo.toml");
    if let Ok(content) = std::fs::read_to_string(&manifest) {
        if let Some(name) = parse_cargo_package_name(&content) {
            return Some(name);
        }
    }

    cwd.file_name()
        .and_then(|n| n.to_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Minimal parser for the `name` key inside the `[package]` table of a
/// `Cargo.toml` file. Avoids adding a TOML dependency for a single field.
fn parse_cargo_package_name(content: &str) -> Option<String> {
    let mut in_package = false;
    for line in content.lines() {
        let trimmed = line.trim();
        if let Some(stripped) = trimmed.strip_prefix('[') {
            in_package = stripped.trim_end_matches(']').trim() == "package";
            continue;
        }
        if !in_package {
            continue;
        }
        let Some(rest) = trimmed.strip_prefix("name") else {
            continue;
        };
        let rest = rest.trim_start();
        let Some(rest) = rest.strip_prefix('=') else {
            continue;
        };
        let rest = rest.trim().strip_prefix('"')?;
        let end = rest.find('"')?;
        let name = rest[..end].trim();
        if !name.is_empty() {
            return Some(name.to_string());
        }
    }
    None
}

// Bounds reservations for deliberately retained String spare capacity,
// not payload volume, allocator overhead, or physical heap/RSS.
const MAX_OUTBOUND_SPARE_BYTES: usize = 128 * 1024;

#[derive(Debug)]
struct SpareCapacityLease {
    used: Arc<AtomicUsize>,
    bytes: usize,
}

impl SpareCapacityLease {
    fn reserve(used: &Arc<AtomicUsize>, bytes: usize) -> Option<Self> {
        if bytes == 0 || bytes > MAX_OUTBOUND_SPARE_BYTES {
            return None;
        }
        let mut current = used.load(Ordering::Relaxed);
        loop {
            let next = current.checked_add(bytes)?;
            if next > MAX_OUTBOUND_SPARE_BYTES {
                return None;
            }
            match used.compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => break,
                Err(actual) => current = actual,
            }
        }
        Some(Self {
            used: Arc::clone(used),
            bytes,
        })
    }
}

impl Drop for SpareCapacityLease {
    fn drop(&mut self) {
        self.used.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

impl std::fmt::Debug for PreparedEnvelope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedEnvelope")
            .field("bytes", &self.payload.len())
            .finish_non_exhaustive()
    }
}
pub(crate) struct PreparedEnvelope {
    /// Written only on connection `.0`: a restricted call (`.1`, failed on
    /// another one) or an `unregisterfunction`.
    restricted: Option<(u64, Option<Uuid>)>,
    call_deadline: Option<tokio::time::Instant>,
    required_policy: Option<Box<PolicyPublication>>,
    pub(crate) payload: Utf8Bytes,
    registration_key: Option<String>,
    /// An observe message (`observe`, `unobserve`, `observerack`, reports,
    /// stats): only for an engine that advertised observe.
    observe_family: bool,
    /// A report frame's bytes, held against the report buffer's bound until
    /// the frame is written or dropped.
    report_lease: Option<crate::reporter::ReportLease>,
    /// The `registerfunction` of a function that needs `observe.v2`: sent
    /// again once the next connection's engine advertises it.
    v2_registration: bool,
    /// Identity of the publication, not the current entry for its wire ID.
    registration: Option<Box<RegistrationFrame>>,
    /// The invocation of a call whose caller waits in `pending`: not written
    /// once the caller is gone.
    waiting_id: Option<Box<Uuid>>,
    /// Goes out before the connection's hello: a frame of the connection
    /// itself, not one that the user's code made.
    before_hello: bool,
    /// When the user's code made it, among the frames and the observers of
    /// this process ([`crate::observe::next_seq`]).
    order: u64,
    /// A write of it failed: it may have reached the peer anyway.
    write_failed: bool,
    // The payload is dropped before its lease; send_ws borrows the envelope
    // throughout its shared-byte clone and network await.
    _spare_capacity: Option<SpareCapacityLease>,
}

struct PolicyPublication {
    token: Uuid,
    entry: Arc<FunctionEntry>,
    epoch: u64,
    /// A local write completion for a policy-dependent void call, not a wire ID.
    void_receipt: Option<Uuid>,
}

struct RegistrationFrame {
    entry: Arc<FunctionEntry>,
    /// The connection it was made for: on any other it is not written.
    epoch: u64,
    /// It was let out once ([`IIIClient::admit`]), so its payload is what goes
    /// on the wire.
    admitted: bool,
}

// Socket-local indexes, retired together on unregister, withdrawal and reconnect.
struct WirePublication {
    entry: Arc<FunctionEntry>,
    effective: Option<String>,
    refused: bool,
}

#[derive(Default)]
struct RegistrationReplies {
    namespace: Option<String>,
    by_token: HashMap<Uuid, WirePublication>,
    submitted: HashMap<String, Uuid>,
    effective: HashMap<String, Uuid>,
}

impl RegistrationReplies {
    fn retire(&mut self, entry: &Arc<FunctionEntry>) {
        let Some(&token) = self.submitted.get(&entry.id) else {
            return;
        };
        if !self
            .by_token
            .get(&token)
            .is_some_and(|p| Arc::ptr_eq(&p.entry, entry))
        {
            return;
        }
        self.submitted.remove(&entry.id);
        if let Some(id) = self.by_token.remove(&token).and_then(|p| p.effective) {
            if self.effective.get(&id) == Some(&token) {
                self.effective.remove(&id);
            }
        }
    }

    fn start(&mut self, entry: &Arc<FunctionEntry>, token: Uuid) {
        self.retire(entry);
        self.submitted.insert(entry.id.clone(), token);
        self.by_token.insert(
            token,
            WirePublication {
                entry: entry.clone(),
                effective: None,
                refused: false,
            },
        );
    }

    fn namespace(&self) -> &str {
        self.namespace
            .as_deref()
            .unwrap_or(crate::protocol::DEFAULT_NAMESPACE)
    }
}

fn outbound_ws_frames(payload: &Utf8Bytes) -> Vec<WsMessage> {
    if payload.len() <= MAX_JSON_FRAME_BYTES {
        return vec![WsMessage::Text(payload.clone())];
    }

    let payload: Bytes = payload.clone().into();
    (0..payload.len())
        .step_by(JSON_FRAGMENT_BYTES)
        .map(|offset| {
            let end = (offset + JSON_FRAGMENT_BYTES).min(payload.len());
            let opcode = if offset == 0 {
                Data::Text
            } else {
                Data::Continue
            };
            let is_final = end == payload.len();
            WsMessage::Frame(Frame::message(
                payload.slice(offset..end),
                OpCode::Data(opcode),
                is_final,
            ))
        })
        .collect()
}

impl PreparedEnvelope {
    pub(crate) fn from_json(
        mut payload: String,
        registration_key: Option<String>,
        budget: Option<&Arc<AtomicUsize>>,
    ) -> Self {
        let spare = payload.capacity() - payload.len();
        let lease = budget.and_then(|used| SpareCapacityLease::reserve(used, spare));
        if spare != 0 && lease.is_none() {
            // Compact disconnected/control messages and exhausted budgets.
            payload.shrink_to_fit();
        }
        Self {
            restricted: None,
            call_deadline: None,
            required_policy: None,
            payload: payload.into(),
            registration_key,
            observe_family: false,
            report_lease: None,
            v2_registration: false,
            registration: None,
            waiting_id: None,
            before_hello: false,
            order: crate::observe::next_seq(),
            write_failed: false,
            _spare_capacity: lease,
        }
    }

    /// Holds the frame's bytes against the report bound while it waits.
    pub(crate) fn with_report_lease(mut self, lease: crate::reporter::ReportLease) -> Self {
        self.report_lease = Some(lease);
        self
    }

    /// Marks an observe message; see [`IIIClient::hold_observe_frames`].
    pub(crate) fn observe_family(mut self) -> Self {
        self.observe_family = true;
        self
    }

    fn v2_registration(mut self) -> Self {
        self.v2_registration = true;
        self
    }

    /// The caller that waits for this policy-dependent `void` call's write.
    fn void_receipt(&self) -> Option<Uuid> {
        self.required_policy
            .as_ref()
            .and_then(|policy| policy.void_receipt)
    }

    /// Whether something other than the connection can stop it while it waits
    /// for the socket: its caller gives up, or its function is removed.
    fn may_be_called_off(&self) -> bool {
        self.waiting_id.is_some() || self.call_deadline.is_some() || self.required_policy.is_some()
    }
}

fn is_observe_family(message: &Message) -> bool {
    matches!(
        message,
        Message::Observe { .. }
            | Message::Unobserve { .. }
            | Message::ObserverAck { .. }
            | Message::InvocationsObserved { .. }
            | Message::LocalInvocationStats { .. }
    )
}

/// This client's observers by id (decision 56).
#[derive(Default)]
pub(crate) struct ObserverBook {
    /// The handle that holds each id: from its `observe` call until its
    /// `dispose` is called or the engine disposes it. Replayed on every
    /// connection that supports observe, in creation order
    /// ([`ObserverEntry::seq`]).
    held: HashMap<String, Arc<ObserverEntry>>,
    /// The connection epoch whose engine takes an `observe` as it is made:
    /// set once the frames held across a reconnect went out, so an
    /// `unobserve` queued while disconnected precedes every `observe`.
    open_epoch: Option<u64>,
    /// Per id, the handles whose `observe` went out on the current
    /// connection, oldest first. The engine reads a connection's messages in
    /// order and answers every `observe` with one `observeresult`, in that
    /// order: the order of its answers says which handle each is for.
    routes: HashMap<String, VecDeque<ObserverRoute>>,
}

/// A handle whose `observe` went out on a connection.
struct ObserverRoute {
    entry: Arc<ObserverEntry>,
    /// The connection epoch it went out on.
    epoch: u64,
    /// Its `observeresult` arrived.
    answered: bool,
}

/// Which answer of the engine names an observer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ObserverAnswer {
    /// `observeresult`: the answer to an `observe`.
    Result,
    /// `observerstatechanged`.
    StateChanged,
}

impl ObserverBook {
    /// The handle an answer for `id` on connection `epoch` is for:
    /// an `observeresult` answers the oldest listed handle that has none
    /// yet, which unlists the handles before it (their ids were freed before
    /// it was made, and their answers came); an `observerstatechanged` is for
    /// the newest listed handle that has its `observeresult`, and is dropped
    /// before any has it. A handle the answer disposes, or whose `observe`
    /// it refuses (`unlists`), is unlisted.
    fn route(
        &mut self,
        id: &str,
        epoch: u64,
        answer: ObserverAnswer,
        unlists: bool,
    ) -> Option<Arc<ObserverEntry>> {
        let listed = self.routes.get_mut(id)?;
        listed.retain(|route| route.epoch == epoch);
        let at = match answer {
            ObserverAnswer::Result => {
                let at = listed.iter().position(|route| !route.answered);
                if let Some(at) = at {
                    listed[at].answered = true;
                    listed.drain(..at);
                    Some(0)
                } else {
                    None
                }
            }
            ObserverAnswer::StateChanged => listed.iter().rposition(|route| route.answered),
        };
        let entry = at.map(|at| {
            let entry = listed[at].entry.clone();
            if unlists {
                listed.remove(at);
            }
            entry
        });
        if listed.is_empty() {
            self.routes.remove(id);
        }
        entry
    }

    /// Routes an `observeresult` in `state` for `id` on connection `epoch`
    /// ([`route`](Self::route)): the handle it answers, and whether it
    /// refuses that handle's `observe`. Every answer in `error` is a
    /// refusal: the engine holds no observer for the handle, whether it
    /// refused a first `observe` or disposed the observer whose replay it
    /// answered. A refused or disposed handle is unlisted.
    fn observe_result(
        &mut self,
        id: &str,
        epoch: u64,
        state: &ObserverState,
    ) -> Option<(Arc<ObserverEntry>, bool)> {
        let refused = *state == ObserverState::Error;
        let unlists = refused || *state == ObserverState::Disposed;
        let entry = self.route(id, epoch, ObserverAnswer::Result, unlists)?;
        Some((entry, refused))
    }

    /// Routes an `observerstatechanged` in `state` for `id` on connection
    /// `epoch` ([`route`](Self::route)): the handle it is for. Only
    /// `disposed` unlists that handle. A handle in `error` stays listed: the
    /// engine holds its observer, and the handle's `dispose()` unobserves it.
    fn state_changed(
        &mut self,
        id: &str,
        epoch: u64,
        state: &ObserverState,
    ) -> Option<Arc<ObserverEntry>> {
        let unlists = *state == ObserverState::Disposed;
        self.route(id, epoch, ObserverAnswer::StateChanged, unlists)
    }

    /// A connection opened or closed: the lists of the one before go.
    fn next_connection(&mut self) {
        self.routes.clear();
        self.open_epoch = None;
    }
}

pub(crate) enum Outbound {
    Message(PreparedEnvelope),
    Shutdown,
}

/// Gets the result as it came: the caller's task reads it.
type PendingInvocation = oneshot::Sender<Result<Payload, Error>>;

struct PendingCall<'a> {
    id: Uuid,
    pending: &'a Mutex<HashMap<Uuid, PendingInvocation>>,
}

impl Drop for PendingCall<'_> {
    fn drop(&mut self) {
        self.pending.lock_or_recover().remove(&self.id);
    }
}

/// Messages that wait for the socket are written together, up to this many
/// bytes of JSON; a larger one goes alone. It bounds what is held in memory
/// and what one write timeout covers.
const MAX_WRITE_BYTES: usize = 64 * 1024;

/// How long a stopping worker waits to send its close frame.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);

/// An `invokefunction` received from the engine.
struct InboundInvocation {
    publication_id: Option<Uuid>,
    namespace: Option<String>,
    fx_context: Option<crate::protocol::FxReference>,
    invocation_id: Option<Uuid>,
    function_id: String,
    data: Payload,
    traceparent: Option<String>,
    baggage: Option<String>,
    metadata: Option<Value>,
    caller: Option<Box<Caller>>,
    observe_depth: Option<u32>,
    activation: Option<Activation>,
}

/// Inject trace context headers for outbound messages.
pub(crate) fn inject_trace_headers() -> (Option<String>, Option<String>) {
    use iii_helpers::observability as context;
    (context::inject_traceparent(), context::inject_baggage())
}

/// Connection state for the III WebSocket client
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IIIConnectionState {
    Disconnected,
    Connecting,
    Connected,
    Reconnecting,
    Failed,
}

/// A function this worker registered, returned by
/// [`IIIClient::register_function`]. Its hook methods are the client's, with
/// the function id filled in; each returns the receiver, for chaining.
///
/// ```rust,no_run
/// # use iii_sdk::{Error, IIIClient, Observer, RegisterFunction};
/// # use serde_json::Value;
/// # fn demo(iii: &IIIClient) {
/// iii.register_function(
///     "orders::on-placed",
///     RegisterFunction::new(|order: Value| Ok::<_, Error>(order)).private(),
/// )
/// .on_observer_removed(|obs: Observer| async move {
///     println!("{} stopped observing", obs.id());
/// });
/// # }
/// ```
#[derive(Clone)]
pub struct FunctionRef {
    pub id: String,
    unregister_fn: Arc<dyn Fn() + Send + Sync>,
    state: Arc<FunctionEntry>,
    iii: IIIClient,
}

impl FunctionRef {
    /// Unregisters the function. Its hooks stay set, for a later
    /// registration of the same id.
    pub fn unregister(&self) {
        (self.unregister_fn)();
    }

    /// Whether any observer is active on this function, in one atomic load and
    /// without allocating. Check it before building an event nobody would
    /// receive.
    ///
    /// ```rust,no_run
    /// # fn demo(row_changed: &iii_sdk::runtime::FunctionRef) {
    /// if !row_changed.is_observed() {
    ///     return; // nothing built, nothing called
    /// }
    /// # }
    /// ```
    #[inline]
    pub fn is_observed(&self) -> bool {
        self.state.is_observed()
    }

    /// Whether `call` would reach anyone. Matched by [`Match::keys`]: an
    /// observer is filed under one of the call's keys, one hash lookup per
    /// key and no allocation for keys borrowed from the call. Otherwise the
    /// call is not looked at: as [`is_observed`](Self::is_observed).
    ///
    /// ```rust,no_run
    /// # use iii_sdk::{Call, CallRequest, IIIClient};
    /// # use serde_json::json;
    /// # async fn demo(iii: &IIIClient, on_tick: &iii_sdk::runtime::FunctionRef) -> Result<(), iii_sdk::Error> {
    /// let call = Call { input: json!({ "expression": "0 * * * * * *" }), ..Call::default() };
    /// if on_tick.is_observed_for(&call) {
    ///     iii.call(CallRequest::new("cron::on-tick", call.input)).await?;
    /// }
    /// # Ok(()) }
    /// ```
    pub fn is_observed_for(&self, call: &Call) -> bool {
        self.state.is_observed_for(call)
    }

    /// The active observers, as the host sees them.
    pub fn observers(&self) -> Vec<Observer> {
        self.state.observers()
    }

    /// Whether calls to this function from this worker currently run
    /// in-process (the engine confirmed it with `local_dispatch: true`).
    pub fn local_dispatch_active(&self) -> bool {
        self.state.local_dispatch()
    }

    /// [`IIIClient::on_observer_added_for`] this function.
    pub fn on_observer_added(&self, hook: impl AddedHook) -> &Self {
        self.iii.on_observer_added_for(&self.id, hook);
        self
    }

    /// [`IIIClient::on_observer_removed_for`] this function.
    pub fn on_observer_removed(&self, hook: impl RemovedHook) -> &Self {
        self.iii.on_observer_removed_for(&self.id, hook);
        self
    }

    /// [`IIIClient::on_observation_match_for`] this function.
    pub fn on_observation_match(&self, rule: Match) -> &Self {
        self.iii.on_observation_match_for(&self.id, rule);
        self
    }

    /// [`IIIClient::on_observation_deliver_for`] this function.
    pub fn on_observation_deliver(&self, hook: impl DeliverHook) -> &Self {
        self.iii.on_observation_deliver_for(&self.id, hook);
        self
    }

    /// [`IIIClient::clear_observer_added_for`] this function.
    pub fn clear_observer_added(&self) -> &Self {
        self.iii.clear_observer_added_for(&self.id);
        self
    }

    /// [`IIIClient::clear_observer_removed_for`] this function.
    pub fn clear_observer_removed(&self) -> &Self {
        self.iii.clear_observer_removed_for(&self.id);
        self
    }

    /// [`IIIClient::clear_observation_match_for`] this function.
    pub fn clear_observation_match(&self) -> &Self {
        self.iii.clear_observation_match_for(&self.id);
        self
    }

    /// [`IIIClient::clear_observation_deliver_for`] this function.
    pub fn clear_observation_deliver(&self) -> &Self {
        self.iii.clear_observation_deliver_for(&self.id);
        self
    }
}

pub(crate) fn json_schema_for<T: schemars::JsonSchema>() -> Option<Value> {
    serde_json::to_value(
        schemars::r#gen::SchemaSettings::draft07()
            .into_generator()
            .into_root_schema_for::<T>(),
    )
    .ok()
}

/// `value` as a `B`, moved, when `A` and `B` are the same type; `value`
/// back otherwise. No allocation either way.
fn same_type<A: 'static, B: 'static>(value: A) -> Result<B, A> {
    let mut slot = Some(value);
    match (&mut slot as &mut dyn std::any::Any).downcast_mut::<Option<B>>() {
        Some(same) => Ok(same.take().expect("the slot is filled")),
        None => Err(slot.expect("the slot is filled")),
    }
}

/// A handler's input as its `T`: a `Value` handler gets the value itself,
/// any other type deserializes it. An array never becomes a struct with named
/// fields, see [`ArrayInput`].
pub(crate) fn handler_input<T: serde::de::DeserializeOwned + 'static>(
    input: Value,
) -> Result<T, Error> {
    same_type::<Value, T>(input)
        .or_else(|input| {
            if input.is_array() {
                <T as serde::Deserialize>::deserialize(ArrayInput(input))
            } else {
                serde_json::from_value(input)
            }
        })
        .map_err(|e: serde_json::Error| Error::Serde(e.to_string()))
}

/// An array input, for any type but a struct with named fields.
///
/// serde also reads such a struct from an array, field by field. The engine
/// writes `_caller_worker_id` into an object only, so in an array the field
/// that should hold it would hold what the sender chose. An untagged or
/// internally tagged enum asks for any value first, so one with struct
/// variants still takes an array.
struct ArrayInput(Value);

impl<'de> serde::Deserializer<'de> for ArrayInput {
    type Error = serde_json::Error;

    fn deserialize_struct<V: serde::de::Visitor<'de>>(
        self,
        name: &'static str,
        _fields: &'static [&'static str],
        _visitor: V,
    ) -> Result<V::Value, Self::Error> {
        Err(serde::de::Error::custom(format_args!(
            "expected an object for `{name}`, got an array"
        )))
    }

    // What is inside is still the input itself, so it stays an `ArrayInput`.
    fn deserialize_newtype_struct<V: serde::de::Visitor<'de>>(
        self,
        name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        // `RawValue` is a newtype only `Value` knows how to read.
        if name.starts_with("$serde_json::private") {
            return self.0.deserialize_newtype_struct(name, visitor);
        }
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_option<V: serde::de::Visitor<'de>>(
        self,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        visitor.visit_some(self)
    }

    fn deserialize_map<V: serde::de::Visitor<'de>>(
        self,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.0.deserialize_map(visitor)
    }

    fn deserialize_any<V: serde::de::Visitor<'de>>(
        self,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.0.deserialize_any(visitor)
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf unit unit_struct seq tuple tuple_struct enum identifier
        ignored_any
    }
}

/// A handler's return value as JSON: a `Value` is the value itself, any
/// other type serializes.
pub(crate) fn handler_output<R: serde::Serialize + 'static>(output: R) -> Result<Value, Error> {
    same_type::<R, Value>(output)
        .or_else(|output| serde_json::to_value(&output).map_err(|e| Error::Serde(e.to_string())))
}

/// Helper trait used internally to convert a sync function into a
/// [`RemoteFunctionHandlerWithMetadata`].
#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a sync handler of `RegisterFunction::new`",
    note = "a handler takes the request `T: Deserialize + JsonSchema`, and the metadata `Option<Value>` as an optional second argument, and returns `Result<R, iii_sdk::Error>` with `R: Serialize + JsonSchema`"
)]
pub trait IntoSyncHandler<Marker>: Send + Sync + 'static {
    fn into_handler(self) -> RemoteFunctionHandlerWithMetadata;
    /// The handler that the SDK calls, which also takes JSON text.
    #[doc(hidden)]
    fn into_payload_handler(self) -> PayloadHandler
    where
        Self: Sized,
    {
        payload::from_tree_handler(self.into_handler())
    }
    fn request_format() -> Option<Value> {
        None
    }
    fn response_format() -> Option<Value> {
        None
    }
}

// 1-arg sync, deserializes the entire JSON input as T (a `Value` input and
// result pass as is).
//
// Error type is fixed to [`Error`] (instead of generic `E: Display`) so
// closures using bare `Ok(...)` infer cleanly without explicit error
// annotations, required for ergonomic registration of `Fn(Value) -> ...`
// handlers. Other error types convert via `From<E> for Error` (impls
// for `String` / `&str` / `serde_json::Error` ship with the SDK).
impl<F, T, R> IntoSyncHandler<(T, R)> for F
where
    F: Fn(T) -> Result<R, Error> + Send + Sync + 'static,
    T: serde::de::DeserializeOwned + schemars::JsonSchema + Send + 'static,
    R: serde::Serialize + schemars::JsonSchema + Send + 'static,
{
    fn into_handler(self) -> RemoteFunctionHandlerWithMetadata {
        payload::into_tree_handler(self.into_payload_handler())
    }

    fn into_payload_handler(self) -> PayloadHandler {
        Arc::new(move |payload: Payload, _metadata: Option<Value>| {
            let form = payload.form();
            let output = payload
                .read::<T>()
                .and_then(&self)
                .and_then(|output| form.write(output));
            Box::pin(async move { output })
        })
    }

    fn request_format() -> Option<Value> {
        json_schema_for::<T>()
    }

    fn response_format() -> Option<Value> {
        json_schema_for::<R>()
    }
}

// 2-arg sync, deserializes the entire JSON input as T (a `Value` input and
// result pass as is) and passes the per-invocation metadata sidecar as the
// second handler argument.
impl<F, T, R> IntoSyncHandler<(T, Option<Value>, R)> for F
where
    F: Fn(T, Option<Value>) -> Result<R, Error> + Send + Sync + 'static,
    T: serde::de::DeserializeOwned + schemars::JsonSchema + Send + 'static,
    R: serde::Serialize + schemars::JsonSchema + Send + 'static,
{
    fn into_handler(self) -> RemoteFunctionHandlerWithMetadata {
        payload::into_tree_handler(self.into_payload_handler())
    }

    fn into_payload_handler(self) -> PayloadHandler {
        Arc::new(move |payload: Payload, metadata: Option<Value>| {
            let form = payload.form();
            let output = payload
                .read::<T>()
                .and_then(|arg| self(arg, metadata))
                .and_then(|output| form.write(output));
            Box::pin(async move { output })
        })
    }

    fn request_format() -> Option<Value> {
        json_schema_for::<T>()
    }

    fn response_format() -> Option<Value> {
        json_schema_for::<R>()
    }
}

// =============================================================================
// IntoAsyncHandler, async function schema-extraction trait
// =============================================================================

/// Helper trait used internally to convert an async function into a
/// [`RemoteFunctionHandlerWithMetadata`].
#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not an async handler of `RegisterFunction::new_async`",
    note = "a handler takes the request `T: Deserialize + JsonSchema`, and the metadata `Option<Value>` as an optional second argument, and returns a `Send + 'static` future of `Result<R, iii_sdk::Error>` with `R: Serialize + JsonSchema`"
)]
pub trait IntoAsyncHandler<Marker>: Send + Sync + 'static {
    fn into_handler(self) -> RemoteFunctionHandlerWithMetadata;
    /// The handler that the SDK calls, which also takes JSON text.
    #[doc(hidden)]
    fn into_payload_handler(self) -> PayloadHandler
    where
        Self: Sized,
    {
        payload::from_tree_handler(self.into_handler())
    }
    fn request_format() -> Option<Value> {
        None
    }
    fn response_format() -> Option<Value> {
        None
    }
}

/// Build the dispatchable handler for a typed async function: the JSON input
/// as `T`, `f`, and its result as JSON, a `Value` passed as is both ways. The
/// result is of the input's form.
/// Deserialization failures surface as [`Error::Serde`].
fn async_handler<F, T, Fut, R>(f: F) -> PayloadHandler
where
    F: Fn(T) -> Fut + Send + Sync + 'static,
    T: serde::de::DeserializeOwned + Send + 'static,
    Fut: std::future::Future<Output = Result<R, Error>> + Send + 'static,
    R: serde::Serialize + Send + 'static,
{
    Arc::new(
        move |payload: Payload,
              _metadata: Option<Value>|
              -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<Payload, Error>> + Send>,
        > {
            let form = payload.form();
            match payload.read::<T>() {
                Ok(arg) => {
                    let fut = f(arg);
                    Box::pin(async move { fut.await.and_then(|output| form.write(output)) })
                }
                Err(err) => Box::pin(async move { Err(err) }),
            }
        },
    )
}

/// Build the dispatchable handler for a typed async function that also accepts
/// per-invocation metadata as its second argument.
fn async_handler_with_metadata<F, T, Fut, R>(f: F) -> PayloadHandler
where
    F: Fn(T, Option<Value>) -> Fut + Send + Sync + 'static,
    T: serde::de::DeserializeOwned + Send + 'static,
    Fut: std::future::Future<Output = Result<R, Error>> + Send + 'static,
    R: serde::Serialize + Send + 'static,
{
    Arc::new(
        move |payload: Payload,
              metadata: Option<Value>|
              -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<Payload, Error>> + Send>,
        > {
            let form = payload.form();
            match payload.read::<T>() {
                Ok(arg) => {
                    let fut = f(arg, metadata);
                    Box::pin(async move { fut.await.and_then(|output| form.write(output)) })
                }
                Err(err) => Box::pin(async move { Err(err) }),
            }
        },
    )
}

// 1-arg async, deserializes the entire JSON input as T (a `Value` input and
// result pass as is).
//
// Error type is fixed to [`Error`] (see [`IntoSyncHandler`] for the
// rationale). Use `From<E> for Error` to lift custom error types,
// or `?` propagation in the closure body.
impl<F, T, Fut, R> IntoAsyncHandler<(T, Fut, R)> for F
where
    F: Fn(T) -> Fut + Send + Sync + 'static,
    T: serde::de::DeserializeOwned + schemars::JsonSchema + Send + 'static,
    Fut: std::future::Future<Output = Result<R, Error>> + Send + 'static,
    R: serde::Serialize + schemars::JsonSchema + Send + 'static,
{
    fn into_handler(self) -> RemoteFunctionHandlerWithMetadata {
        payload::into_tree_handler(self.into_payload_handler())
    }

    fn into_payload_handler(self) -> PayloadHandler {
        async_handler(self)
    }

    fn request_format() -> Option<Value> {
        json_schema_for::<T>()
    }

    fn response_format() -> Option<Value> {
        json_schema_for::<R>()
    }
}

// 2-arg async, deserializes the entire JSON input as T (a `Value` input and
// result pass as is) and passes the per-invocation metadata sidecar as the
// second handler argument.
impl<F, T, Fut, R> IntoAsyncHandler<(T, Option<Value>, Fut, R)> for F
where
    F: Fn(T, Option<Value>) -> Fut + Send + Sync + 'static,
    T: serde::de::DeserializeOwned + schemars::JsonSchema + Send + 'static,
    Fut: std::future::Future<Output = Result<R, Error>> + Send + 'static,
    R: serde::Serialize + schemars::JsonSchema + Send + 'static,
{
    fn into_handler(self) -> RemoteFunctionHandlerWithMetadata {
        payload::into_tree_handler(self.into_payload_handler())
    }

    fn into_payload_handler(self) -> PayloadHandler {
        async_handler_with_metadata(self)
    }

    fn request_format() -> Option<Value> {
        json_schema_for::<T>()
    }

    fn response_format() -> Option<Value> {
        json_schema_for::<R>()
    }
}

// =============================================================================
// RegisterFunction, single registration builder
// =============================================================================

fn empty_message() -> RegisterFunctionMessage {
    RegisterFunctionMessage::with_id(String::new())
}

/// Function registration builder.
///
/// The function ID is supplied separately at registration time via
/// [`IIIClient::register_function`], `RegisterFunction` only carries the handler
/// and optional metadata.
///
/// Constructors:
/// - [`RegisterFunction::new`][]: sync function. Accepts both typed handlers
///   (schemas auto-extracted via `schemars`) and `Fn(Value, Option<Value>) -> Result<Value, Error>`
///   closures. The second argument is the per-invocation metadata sidecar and
///   is `None` when absent. A `Value` input or result passes as is; other
///   types go through serde.
/// - [`RegisterFunction::new_async`][]: async equivalent of `new`.
/// - [`RegisterFunction::http`][]: function invoked over HTTP (Lambda,
///   Cloudflare Workers, etc.).
///
/// Builder methods (all consume `self`):
/// - [`description`](Self::description)
/// - [`metadata`](Self::metadata)
/// - [`request_format`](Self::request_format): overrides any auto-extracted schema.
/// - [`response_format`](Self::response_format): overrides any auto-extracted
///   schema; it describes what observers observe.
/// - [`args_format`](Self::args_format): the observers' args.
/// - [`private`](Self::private): only this worker calls it.
/// - [`observable`](Self::observable): `false` refuses every observer.
/// - [`local_dispatch`](Self::local_dispatch): opt out of in-process calls.
/// - [`trace_payloads`](Self::trace_payloads) and
///   [`trace_payloads_when`](Self::trace_payloads_when): keep calls' payloads
///   off the function's own `execute` span.
/// - [`trace_error_details`](Self::trace_error_details): keep a failed call's
///   error text off that span.
///
/// The handler's return value is what observers observe. An event source's
/// handler returns the event it is called with. What the worker does when
/// the function is observed is set with hooks: see [`hooks`](crate::hooks).
pub struct RegisterFunction {
    /// The options: its schemas are the ones set with the builder.
    message: RegisterFunctionMessage,
    /// The schemas derived from the handler's types, apart from the options:
    /// a `null` option leaves them in place.
    derived: DerivedSchemas,
    handler: Option<PayloadHandler>,
    local_dispatch: bool,
    trace_payloads: Option<TracePayloads>,
    trace_error_details: bool,
}

/// The request and response schemas of a handler's types.
#[derive(Default)]
struct DerivedSchemas {
    request: Option<Value>,
    response: Option<Value>,
}

/// The parts of a [`RegisterFunction`].
pub(crate) struct RegistrationParts {
    pub message: RegisterFunctionMessage,
    pub handler: Option<PayloadHandler>,
    pub local_dispatch: bool,
    pub trace_payloads: Option<TracePayloads>,
    pub trace_error_details: bool,
}

impl RegisterFunction {
    /// Create a registration for a **sync** typed function.
    ///
    /// Auto-extracts `request_format` / `response_format` from the function's
    /// argument and return types via `schemars`.
    pub fn new<F, M>(f: F) -> Self
    where
        F: IntoSyncHandler<M>,
    {
        Self {
            message: empty_message(),
            derived: DerivedSchemas {
                request: F::request_format(),
                response: F::response_format(),
            },
            handler: Some(f.into_payload_handler()),
            local_dispatch: true,
            trace_payloads: None,
            trace_error_details: true,
        }
    }

    /// Create a registration for an **async** typed function.
    ///
    /// Auto-extracts `request_format` / `response_format` from the function's
    /// argument and return types via `schemars`.
    pub fn new_async<F, M>(f: F) -> Self
    where
        F: IntoAsyncHandler<M>,
    {
        Self {
            message: empty_message(),
            derived: DerivedSchemas {
                request: F::request_format(),
                response: F::response_format(),
            },
            handler: Some(f.into_payload_handler()),
            local_dispatch: true,
            trace_payloads: None,
            trace_error_details: true,
        }
    }

    /// Create a registration for an **HTTP-invoked** function (Lambda,
    /// Cloudflare Workers, etc.). No local handler runs.
    #[deprecated(
        note = "HttpInvocationConfig is deprecated (iii-http-functions) and will be removed in an upcoming release. Behavior is unchanged for now. Migration guide: https://iii.dev/docs/upgrading/migrate-from-http-functions"
    )]
    pub fn http(config: HttpInvocationConfig) -> Self {
        let mut message = empty_message();
        message.invocation = Some(config);
        Self {
            message,
            derived: DerivedSchemas::default(),
            handler: None,
            local_dispatch: true,
            trace_payloads: None,
            trace_error_details: true,
        }
    }

    /// Set the function description.
    pub fn description(mut self, desc: impl Into<String>) -> Self {
        self.message.description = Some(desc.into());
        self
    }

    /// Set function metadata.
    pub fn metadata(mut self, meta: Value) -> Self {
        self.message.metadata = Some(meta);
        self
    }

    /// Set the request format schema. Overrides any auto-extracted schema.
    /// `null` clears only this option: the schema then comes from the
    /// handler's types, else from the function's `interface.json` entry.
    pub fn request_format(mut self, schema: Value) -> Self {
        self.message.request_format = Some(schema);
        self
    }

    /// Set the response format schema. Overrides any auto-extracted schema.
    /// `null` clears only this option: the schema then comes from the
    /// handler's types, else from the function's `interface.json` entry.
    pub fn response_format(mut self, schema: Value) -> Self {
        self.message.response_format = Some(schema);
        self
    }

    /// The JSON Schema of the observers' `args`, generated from `T`. The
    /// engine validates every `observe` against it (`INVALID_ARGS`) before
    /// the added hooks run, and they read the args with
    /// [`Observer::args`]. `#[serde(deny_unknown_fields)]` on `T` rejects
    /// argument typos. A function without it takes no args.
    ///
    /// Needs an engine that advertised `observe.v2`, as do
    /// [`private`](Self::private) and [`observable(false)`](Self::observable):
    /// against an older one the function stays unregistered, and the SDK logs
    /// `UNSUPPORTED` once.
    pub fn args_format<T: schemars::JsonSchema>(self) -> Self {
        self.args_format_value(json_schema_for::<T>().unwrap_or(Value::Null))
    }

    /// [`args_format`](Self::args_format) from a JSON Schema value.
    pub fn args_format_value(mut self, schema: Value) -> Self {
        self.message.args_format = Some(schema);
        self
    }

    /// Only this worker may call the function; any worker may observe it,
    /// and its observers receive every call this worker makes. The engine
    /// refuses a call from another connection (`FORBIDDEN`), and the function
    /// as an observer's target. For event sources, whose calls from anywhere
    /// else would be forged events.
    ///
    /// This worker's own calls pass the input and the result by move, as
    /// every local call does: a handler that takes and returns [`Value`]
    /// gets the caller's value, and the caller gets the handler's, neither
    /// copied. A handler of other types costs its serde conversion only.
    pub fn private(mut self) -> Self {
        self.message.private = true;
        self
    }

    /// `false`: nobody may observe the function (`NOT_OBSERVABLE`), for one
    /// whose payloads carry credentials. Default `true`.
    pub fn observable(mut self, observable: bool) -> Self {
        self.message.observable = observable;
        self
    }

    /// Whether calls to this function from this same worker may run
    /// in-process once the engine allows it. Default `true`.
    ///
    /// A local call runs on the caller's task, and a sync handler
    /// ([`RegisterFunction::new`]) runs inline on it. The call's timeout then
    /// cannot interrupt it (it never yields), and the caller waits for it
    /// however long it takes: make a handler that can block async, or opt it
    /// out here.
    pub fn local_dispatch(mut self, enabled: bool) -> Self {
        self.local_dispatch = enabled;
        self
    }

    /// `false`: no call's input or output is recorded on the function's own
    /// `execute` span (the `iii.invocation.input` and `iii.invocation.output`
    /// events), for a function whose payloads are a person's own data.
    /// Default `true`, unless the process sets `III_DISABLE_TRACE_PAYLOADS`,
    /// which turns them off for every function; `true` does not override it.
    ///
    /// Only this function's span: an observer that captures the call, and a
    /// caller that passes the result on, record what they receive under
    /// their own settings. The span itself, its status and a failed call's
    /// `exception` event are still recorded, and an error's message can
    /// quote the input (a typed handler's deserialization error does):
    /// [`trace_error_details`](Self::trace_error_details) keeps it out. A
    /// function registered with [`http`](Self::http) runs no handler here,
    /// so this has no effect on it. The last of `trace_payloads` and
    /// [`trace_payloads_when`](Self::trace_payloads_when) called wins.
    pub fn trace_payloads(mut self, enabled: bool) -> Self {
        self.trace_payloads = (!enabled).then_some(TracePayloads::Never);
        self
    }

    /// Records a call's input and output on the function's own `execute`
    /// span only when `record` returns `true` for the call's input: a
    /// function that serves many callers can keep some calls out of the
    /// traces, by what the input names. `record` runs before the handler, in
    /// the same invocation scope and on the same input, and only while
    /// payloads are recorded at all (a recording span, without
    /// `III_DISABLE_TRACE_PAYLOADS`); the output follows the same decision. A
    /// panic in it records nothing (where panics unwind), but its message
    /// still reaches the process's panic hook, which by default prints it to
    /// stderr: return `false` rather than panic,
    /// since a panic's message (an `unwrap`'s error too) can quote the input.
    /// What is still recorded is as for
    /// [`trace_payloads`](Self::trace_payloads); admit what is known to be safe
    /// rather than exclude what is not, so an input that names nothing records
    /// nothing. It runs on the dispatch path for every recorded call: keep it
    /// cheap, with no I/O. The last of `trace_payloads` and
    /// `trace_payloads_when` called wins.
    pub fn trace_payloads_when<F>(mut self, record: F) -> Self
    where
        F: Fn(&Value) -> bool + Send + Sync + 'static,
    {
        self.trace_payloads = Some(TracePayloads::When(Arc::new(record)));
        self
    }

    /// `false`: a failed call leaves no error text on the function's own
    /// `execute` span, for a function whose errors can quote a person's own
    /// data. That span still ends with an error status, but without a
    /// description, and its `exception` event carries the `exception.type`
    /// (the error's [`code`](Error::code) when it has one, as an
    /// [`Error::Remote`] does, else `InvocationError`) without the message
    /// and the stacktrace. The error is also left out of the
    /// `iii.invocation.output` event of the failed call, and of the warning
    /// the SDK logs when a call nobody waits for fails. Default `true`.
    ///
    /// The caller gets the whole error either way, and records it under its
    /// own settings, as does an observer that captures it. The input and
    /// output are [`trace_payloads`](Self::trace_payloads)' to decide. A
    /// panic's message still reaches the process's panic hook, which by
    /// default prints it to stderr. A function registered with
    /// [`http`](Self::http) runs no handler here, so this has no effect on
    /// it.
    pub fn trace_error_details(mut self, enabled: bool) -> Self {
        self.trace_error_details = enabled;
        self
    }

    /// The registration, with its schemas: the options first, then the
    /// handler's types. A `null` option counts as no option.
    pub(crate) fn into_parts(self) -> RegistrationParts {
        let Self {
            mut message,
            derived,
            handler,
            local_dispatch,
            trace_payloads,
            trace_error_details,
        } = self;
        let first = |option: Option<Value>, derived: Option<Value>| {
            option
                .filter(|s| !s.is_null())
                .or(derived.filter(|s| !s.is_null()))
        };
        message.request_format = first(message.request_format.take(), derived.request);
        message.response_format = first(message.response_format.take(), derived.response);
        RegistrationParts {
            message,
            handler,
            local_dispatch,
            trace_payloads,
            trace_error_details,
        }
    }
}

/// The first retry before a worker has ever connected; it doubles up to
/// [`ConnTimings::retry_delay`].
const FIRST_RETRY_DELAY: Duration = Duration::from_millis(50);

/// Connection-loop timings.
///
/// Private knobs — unit tests shorten them to exercise reconnect paths
/// quickly.
// ponytail: knobs stay private; promote to InitOptions when an operator asks.
#[derive(Clone, Copy, Debug)]
struct ConnTimings {
    /// Cap on a single WS connect (TCP + TLS + HTTP upgrade). Without it a
    /// stalled socket wedges the reconnect loop forever (MOT-3857).
    connect_timeout: Duration,
    /// How often to send a WS ping so an idle link produces traffic.
    ping_interval: Duration,
    /// Reconnect if no frame (pongs included) arrives for this long —
    /// detects half-open sockets where the engine already dropped us and
    /// unregistered our functions.
    idle_timeout: Duration,
    /// Delay between reconnect attempts.
    retry_delay: Duration,
    /// The longest that the calls made on a new connection wait for its
    /// hello and the registrations.
    hello_wait: Duration,
}

impl Default for ConnTimings {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(10),
            ping_interval: Duration::from_secs(20),
            idle_timeout: Duration::from_secs(60),
            retry_delay: Duration::from_secs(2),
            hello_wait: HELLO_WARN_AFTER,
        }
    }
}

pub(crate) struct IIIInner {
    address: String,
    outbound: mpsc::UnboundedSender<Outbound>,
    spare_capacity_budget: Arc<AtomicUsize>,
    pub(crate) receiver: Mutex<Option<mpsc::UnboundedReceiver<Outbound>>>,
    pub(crate) running: AtomicBool,
    started: AtomicBool,
    pending: Mutex<HashMap<Uuid, PendingInvocation>>,
    functions: Mutex<HashMap<String, RemoteFunctionData>>,
    /// Observer hooks, by function id and for every function.
    pub(crate) hooks: HookStore,
    worker_metadata: Mutex<Option<WorkerMetadata>>,
    /// iii fx: the `interface.json` of the worker, read once at the start.
    interface: crate::interface::Interface,
    /// The `fx` of `engine::workers::register`, resolved before connecting.
    /// `None`: no `fx` key.
    fx: Option<Value>,
    connection_state: Mutex<IIIConnectionState>,
    /// Set when the engine rejects registration (fatal, no reconnect).
    fatal_error: Mutex<Option<Error>>,
    connection_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    headers: Mutex<Option<HashMap<String, String>>>,
    otel_config: Mutex<Option<OtelConfig>>,
    timings: Mutex<ConnTimings>,
    /// Engine-assigned worker id from `WorkerRegistered`; presented back via
    /// `Message::Reattach` on reconnect so the engine retires the previous
    /// connection before the registration replay.
    worker_id: Mutex<Option<String>>,
    /// Secret paired with `worker_id` (from the same `WorkerRegistered`
    /// frame); required by the engine to authorize the reattach — ids alone
    /// are publicly discoverable.
    reattach_token: Mutex<Option<String>>,
    identity_mode: WorkerIdentityMode,
    registration_changed: Notify,
    registration_replies: Mutex<RegistrationReplies>,
    /// The observers this worker created and the engine's answers to them.
    observers: Mutex<ObserverBook>,
    /// `ENGINE_*` on the current connection: unknown until `WorkerRegistered`.
    engine_features: AtomicU8,
    /// The connection epoch whose `WorkerRegistered` (the hello) was read, or
    /// [`NO_HELLO`]: no `registerfunction` goes out on a connection before it.
    hello_epoch: AtomicU64,
    /// The registrations the hello sends: the connection loop writes them
    /// right after it, before anything queued.
    pub(crate) hello_frames: Mutex<Vec<PreparedEnvelope>>,
    /// The last engine advertised observe: outgoing calls carry `caller`.
    engine_observe_last: AtomicBool,
    /// The legacy `on` deprecation (an engine without `observe.capture`:
    /// observer views without `fires_on`, or `source.on` sent) was logged.
    legacy_on_warned: AtomicBool,
    /// The engine on the current connection advertised `observe.capture`:
    /// it announces `fires_on` and never needs `source.on`.
    engine_observe_capture: AtomicBool,
    /// Listeners of [`IIIClient::on_engine_supports_observe`].
    observe_support: Arc<Mutex<ObserveSupport>>,
    /// Functions already named in the `UNSUPPORTED` warning of an engine
    /// without `observe.v2`; cleared by an engine with it.
    warned_unsupported: Mutex<HashSet<String>>,
    /// Incremented on every established connection; a function confirmed on
    /// an older one waits for its new `functionregistered`.
    pub(crate) connection_epoch: AtomicU64,
    pub(crate) engine_fx_context: AtomicBool,
    /// This socket advertised both FX function policy and the reply protocol (`observe.v1`).
    engine_function_policy: AtomicBool,
    engine_publication: AtomicBool,
    /// This worker as a caller: `worker_id` from the engine, `worker_name`.
    identity: ArcSwap<Caller>,
    reporter: Reporter,
    /// Added hook timeout; shortened by tests.
    hook_timeout_ms: AtomicU64,
    /// Observe messages queued on a connection that dropped, waiting for the
    /// next engine's features.
    held_frames: Mutex<Vec<PreparedEnvelope>>,
    /// Lets `iii ps` find this worker. Removed by `shutdown`/`shutdown_async`,
    /// not by the connection thread: a client that exits right after
    /// `shutdown_async` (`iii call`) kills that thread before it ends.
    marker: Mutex<Option<crate::process_marker::Marker>>,
}

crate::thread_safe::thread_safe!(IIIInner {
    address,
    outbound,
    spare_capacity_budget,
    receiver,
    running,
    started,
    pending,
    functions,
    hooks,
    worker_metadata,
    interface,
    fx,
    connection_state,
    fatal_error,
    connection_thread,
    headers,
    otel_config,
    timings,
    worker_id,
    reattach_token,
    identity_mode,
    registration_changed,
    registration_replies,
    observers,
    engine_features,
    hello_epoch,
    hello_frames,
    engine_observe_last,
    legacy_on_warned,
    engine_observe_capture,
    observe_support,
    warned_unsupported,
    connection_epoch,
    engine_fx_context,
    engine_function_policy,
    engine_publication,
    identity,
    reporter,
    hook_timeout_ms,
    held_frames,
    marker,
});

/// WebSocket client for communication with the III Engine.
///
/// Create with [`register_worker`](crate::register_worker).
#[derive(Clone)]
pub struct IIIClient {
    pub(crate) inner: Arc<IIIInner>,
}

/// The clients of this process: each one made and not shut down (or
/// dropped). A received stream binds to the only one alive, and
/// [`current_client`](crate::current_client) gives the only one.
static LIVE_CLIENTS: Mutex<Vec<std::sync::Weak<IIIInner>>> = Mutex::new(Vec::new());

impl IIIClient {
    /// Create a new III with default worker metadata (auto-detected runtime, os, hostname)
    ///
    /// # Panics
    ///
    /// When `III_FX` is bad, as [`register_worker`](crate::register_worker).
    pub fn new(address: &str) -> Self {
        Self::with_metadata(address, WorkerMetadata::default())
    }

    /// Create a new III with custom worker metadata.
    ///
    /// Non-empty managed identity environment variables override matching
    /// metadata fields so an orchestrator can assign the worker identity.
    ///
    /// # Panics
    ///
    /// When `III_FX` is bad, as [`register_worker`](crate::register_worker).
    pub fn with_metadata(address: &str, metadata: WorkerMetadata) -> Self {
        Self::with_identity(address, metadata, WorkerIdentityMode::Managed, None)
    }

    /// Create a client with explicit control over managed environment identity.
    pub(crate) fn with_identity(
        address: &str,
        metadata: WorkerMetadata,
        identity_mode: WorkerIdentityMode,
        fx: Option<Value>,
    ) -> Self {
        let fx = crate::fx_env::resolve(fx);
        let (interface, warning) = crate::interface::Interface::from_env();
        if let Some(warning) = warning {
            tracing::warn!("{warning}");
        }
        Self::with_interface(address, metadata, identity_mode, interface, fx)
    }

    fn with_interface(
        address: &str,
        mut metadata: WorkerMetadata,
        identity_mode: WorkerIdentityMode,
        interface: crate::interface::Interface,
        fx: Option<Value>,
    ) -> Self {
        if identity_mode == WorkerIdentityMode::Managed {
            apply_managed_identity_from_env(&mut metadata);
        }
        let identity = Caller {
            worker_name: Some(metadata.name.clone()),
            ..Caller::default()
        };
        let (tx, rx) = mpsc::unbounded_channel();
        let inner = IIIInner {
            address: address.into(),
            outbound: tx,
            spare_capacity_budget: Arc::new(AtomicUsize::new(0)),
            receiver: Mutex::new(Some(rx)),
            running: AtomicBool::new(false),
            started: AtomicBool::new(false),
            pending: Mutex::new(HashMap::new()),
            functions: Mutex::new(HashMap::new()),
            hooks: HookStore::default(),
            worker_metadata: Mutex::new(Some(metadata)),
            connection_state: Mutex::new(IIIConnectionState::Disconnected),
            fatal_error: Mutex::new(None),
            connection_thread: Mutex::new(None),
            headers: Mutex::new(None),
            otel_config: Mutex::new(None),
            timings: Mutex::new(ConnTimings::default()),
            worker_id: Mutex::new(None),
            reattach_token: Mutex::new(None),
            identity_mode,
            registration_changed: Notify::new(),
            registration_replies: Mutex::new(RegistrationReplies::default()),
            observers: Mutex::new(ObserverBook::default()),
            engine_features: AtomicU8::new(ENGINE_FEATURES_UNKNOWN),
            hello_epoch: AtomicU64::new(NO_HELLO),
            hello_frames: Mutex::new(Vec::new()),
            engine_observe_last: AtomicBool::new(false),
            legacy_on_warned: AtomicBool::new(false),
            engine_observe_capture: AtomicBool::new(false),
            observe_support: Arc::default(),
            warned_unsupported: Mutex::new(HashSet::new()),
            connection_epoch: AtomicU64::new(0),
            engine_fx_context: AtomicBool::new(false),
            engine_function_policy: AtomicBool::new(false),
            engine_publication: AtomicBool::new(false),
            identity: ArcSwap::from_pointee(identity),
            reporter: Reporter::default(),
            hook_timeout_ms: AtomicU64::new(crate::observable::HOOK_TIMEOUT.as_millis() as u64),
            held_frames: Mutex::new(Vec::new()),
            marker: Mutex::new(None),
            interface,
            fx,
        };
        let inner = Arc::new(inner);
        {
            let mut live = LIVE_CLIENTS.lock_or_recover();
            live.retain(|client| client.strong_count() > 0);
            live.push(Arc::downgrade(&inner));
        }
        Self { inner }
    }

    pub(crate) fn from_inner(inner: Arc<IIIInner>) -> Self {
        Self { inner }
    }

    /// The clients of this process, in the order they were made.
    pub(crate) fn of_process() -> Vec<IIIClient> {
        let mut live = LIVE_CLIENTS.lock_or_recover();
        live.retain(|client| client.strong_count() > 0);
        live.iter()
            .filter_map(std::sync::Weak::upgrade)
            .map(IIIClient::from_inner)
            .collect()
    }

    /// Takes this client out of the clients of the process.
    fn leave_process(&self) {
        let me = Arc::downgrade(&self.inner);
        LIVE_CLIENTS
            .lock_or_recover()
            .retain(|client| client.strong_count() > 0 && !client.ptr_eq(&me));
    }

    /// The only client alive in this process (not shut down), if there is
    /// exactly one.
    pub(crate) fn only_live() -> Option<IIIClient> {
        let candidates: Vec<Arc<IIIInner>> = {
            let mut live = LIVE_CLIENTS.lock_or_recover();
            live.retain(|client| client.strong_count() > 0);
            live.iter().filter_map(std::sync::Weak::upgrade).collect()
        };
        let mut alive = candidates.into_iter().filter(|inner| {
            !(inner.started.load(Ordering::SeqCst) && !inner.running.load(Ordering::SeqCst))
        });
        let only = alive.next()?;
        alive.next().is_none().then(|| IIIClient::from_inner(only))
    }

    /// Where this client's streams open their sockets: the engine address and
    /// the handshake headers.
    pub(crate) fn stream_endpoint(&self) -> (String, HashMap<String, String>) {
        (
            self.inner.address.clone(),
            handshake_headers(self.inner.headers.lock_or_recover().clone()),
        )
    }

    pub(crate) fn functions(&self) -> MutexGuard<'_, HashMap<String, RemoteFunctionData>> {
        self.inner.functions.lock_or_recover()
    }

    pub(crate) fn function_entry(&self, function_id: &str) -> Option<Arc<FunctionEntry>> {
        self.functions()
            .get(function_id)
            .map(|data| data.observe.clone())
    }

    pub(crate) fn reporter(&self) -> &Reporter {
        &self.inner.reporter
    }

    pub(crate) fn hook_timeout(&self) -> Duration {
        Duration::from_millis(self.inner.hook_timeout_ms.load(Ordering::Relaxed))
    }

    pub(crate) fn connection_epoch(&self) -> u64 {
        self.inner.connection_epoch.load(Ordering::Acquire)
    }

    /// A connection was established or lost: the observes that went out on
    /// the one before get no more answers here, and the next engine takes
    /// new ones once its held frames went out.
    fn next_connection_epoch(&self, namespace: Option<String>) {
        self.inner.engine_fx_context.store(false, Ordering::Release);
        self.inner
            .engine_publication
            .store(false, Ordering::Release);
        self.inner
            .engine_function_policy
            .store(false, Ordering::Release);
        let mut replies = self.inner.registration_replies.lock_or_recover();
        self.inner.connection_epoch.fetch_add(1, Ordering::AcqRel);
        *replies = RegistrationReplies {
            namespace,
            ..RegistrationReplies::default()
        };
        drop(replies);
        self.inner.registration_changed.notify_waiters();
        self.inner.observers.lock_or_recover().next_connection();
    }

    pub(crate) fn is_running(&self) -> bool {
        self.inner.running.load(Ordering::SeqCst)
    }

    pub(crate) fn is_connected(&self) -> bool {
        self.get_connection_state() == IIIConnectionState::Connected
    }

    pub(crate) fn hooks(&self) -> &HookStore {
        &self.inner.hooks
    }

    /// The engine on the current connection advertised `observe.v1` (or
    /// `observe.v2`, which includes it).
    pub(crate) fn engine_observes(&self) -> bool {
        matches!(
            self.inner.engine_features.load(Ordering::SeqCst),
            ENGINE_WITH_OBSERVE | ENGINE_WITH_OBSERVE_V2
        )
    }

    /// The engine on the current connection advertised `observe.v2`.
    pub(crate) fn engine_observes_v2(&self) -> bool {
        self.inner.engine_features.load(Ordering::SeqCst) == ENGINE_WITH_OBSERVE_V2
    }

    /// The engine on the current connection advertised `observe.capture`.
    pub(crate) fn engine_observes_capture(&self) -> bool {
        self.inner.engine_observe_capture.load(Ordering::SeqCst)
    }

    /// Logs, once per client, that the connected engine lacks
    /// `observe.capture` and its legacy `on` semantics are deprecated.
    fn warn_legacy_on(&self) {
        if !self.inner.legacy_on_warned.swap(true, Ordering::Relaxed) {
            tracing::warn!("{}", crate::protocol::LEGACY_ON_DEPRECATION);
        }
    }

    /// Warns once when an announced observer carries no `fires_on`: its firing
    /// is read from the legacy `on`.
    fn warn_legacy_views(&self, views: &[crate::protocol::ObserverView]) {
        if views.iter().any(|view| view.fires_on.is_none()) {
            self.warn_legacy_on();
        }
    }

    /// The entry of `function_id`, once the views announced with it are
    /// checked for `fires_on`.
    fn warned_function_entry(
        &self,
        function_id: &str,
        views: &[crate::protocol::ObserverView],
    ) -> Option<Arc<FunctionEntry>> {
        self.warn_legacy_views(views);
        self.function_entry(function_id)
    }

    /// This worker as a caller: `{ worker_id, worker_name }`.
    pub(crate) fn self_caller(&self) -> Caller {
        Caller::clone(&self.inner.identity.load())
    }

    fn update_identity(&self, worker_id: Option<String>, worker_name: Option<String>) {
        self.inner.identity.rcu(|current| Caller {
            worker_id: worker_id.clone().or_else(|| current.worker_id.clone()),
            worker_name: worker_name.clone().or_else(|| current.worker_name.clone()),
            ..Caller::default()
        });
    }

    /// `caller` and `observe_depth` for a call made through the engine from
    /// the current task: the handler it runs in, and that handler's caller as
    /// `parent`. Only towards an engine that advertised observe.
    pub(crate) fn outgoing_caller(&self) -> (Option<Box<Caller>>, Option<u32>) {
        if !self.inner.engine_observe_last.load(Ordering::Relaxed) {
            return (None, None);
        }
        with_current(|current| match current {
            None => (None, None),
            Some(cur) => (
                Some(Box::new(Caller {
                    worker_id: None,
                    worker_name: None,
                    function_id: Some(cur.function_id.clone()),
                    invocation_id: Some(cur.invocation_id.clone()),
                    parent: cur.caller.as_ref().and_then(parent_of),
                })),
                (cur.observe_depth > 0).then_some(cur.observe_depth),
            ),
        })
    }

    /// Get the engine WebSocket address this client connects to.
    pub fn address(&self) -> &str {
        &self.inner.address
    }

    /// Set custom worker metadata (call before connect).
    ///
    /// In managed identity mode, process-wide identity environment variables
    /// override the matching metadata fields.
    pub fn set_metadata(&self, mut metadata: WorkerMetadata) {
        if self.inner.identity_mode == WorkerIdentityMode::Managed {
            apply_managed_identity_from_env(&mut metadata);
        }
        self.update_identity(None, Some(metadata.name.clone()));
        *self.inner.worker_metadata.lock_or_recover() = Some(metadata);
    }

    /// Override the worker's target namespace (call before connect). Applied by
    /// [`register_worker`](crate::register_worker) after resolving
    /// `InitOptions.namespace` and `III_NAMESPACE`.
    ///
    /// # Panics
    ///
    /// If `namespace` is empty or only whitespace. `register_worker` resolves
    /// its own namespace before calling this, so the check is here for the
    /// callers that reach it directly: a blank one is the same mistake
    /// wherever it is made, and this entry point skipped it.
    pub fn set_namespace(&self, namespace: impl Into<String>) {
        let namespace = namespace.into();
        reject_blank_namespace(&namespace, "IIIClient::set_namespace");
        if let Some(md) = self.inner.worker_metadata.lock_or_recover().as_mut() {
            md.namespace = Some(namespace);
        }
    }

    /// The effective worker namespace (resolved from `InitOptions.namespace` /
    /// `III_NAMESPACE`), or `None` for the engine's `default`.
    pub fn namespace(&self) -> Option<String> {
        self.inner
            .worker_metadata
            .lock_or_recover()
            .as_ref()
            .and_then(|md| md.namespace.clone())
    }

    /// Fatal error that stopped the worker, if any. Set when the engine rejects
    /// registration (see [`Error::RegistrationRejected`]); the worker does not
    /// reconnect once this is populated.
    pub fn fatal_error(&self) -> Option<Error> {
        self.inner.fatal_error.lock_or_recover().clone()
    }

    /// Wait until the engine accepts this worker's initial registration.
    ///
    /// Returns [`Error::RegistrationRejected`] for a fatal identity conflict,
    /// [`Error::Timeout`] when the deadline expires, and
    /// [`Error::NotConnected`] when called before the client starts or after it
    /// stops.
    pub async fn wait_until_registered(&self, timeout: Duration) -> Result<(), Error> {
        if !self.inner.started.load(Ordering::SeqCst) {
            return Err(Error::NotConnected);
        }

        let deadline = Instant::now() + timeout;
        loop {
            let notified = self.inner.registration_changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            if let Some(err) = self.fatal_error() {
                return Err(err);
            }
            if self.inner.worker_id.lock_or_recover().is_some() {
                return Ok(());
            }
            if !self.inner.running.load(Ordering::SeqCst) {
                return Err(Error::NotConnected);
            }

            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return Err(Error::Timeout);
            }
        }
    }

    /// Set custom HTTP headers for the WebSocket handshake (call before connect).
    pub fn set_headers(&self, headers: HashMap<String, String>) {
        *self.inner.headers.lock_or_recover() = Some(headers);
    }

    /// Set OpenTelemetry configuration (call before connect)
    pub fn set_otel_config(&self, config: OtelConfig) {
        *self.inner.otel_config.lock_or_recover() = Some(config);
    }

    /// The telemetry config, with the engine URL and handshake headers of this
    /// connection filled in when the caller set none.
    fn take_otel_config(&self) -> OtelConfig {
        let mut config = self
            .inner
            .otel_config
            .lock_or_recover()
            .take()
            .unwrap_or_default();
        if config.engine_ws_url.is_none() {
            config.engine_ws_url = Some(self.inner.address.clone());
        }
        config
            .engine_ws_headers
            .get_or_insert_with(|| handshake_headers(self.inner.headers.lock_or_recover().clone()));
        config
    }

    pub(crate) fn connect(&self) {
        if self.inner.started.swap(true, Ordering::SeqCst) {
            return;
        }

        let receiver = self.inner.receiver.lock_or_recover().take();
        let Some(rx) = receiver else { return };

        self.inner.running.store(true, Ordering::SeqCst);

        let iii = self.clone();

        let otel_config = self.take_otel_config();

        *self.inner.marker.lock_or_recover() = Some(crate::process_marker::Marker::announce(
            &self.inner.address,
            self.inner
                .worker_metadata
                .lock_or_recover()
                .as_ref()
                .map(|metadata| metadata.name.as_str()),
        ));

        // Spawn a dedicated OS thread with its own tokio runtime so
        // the connection loop is independent of the caller's runtime.
        // In Rust, a spawned thread does not keep the process alive on its own;
        // call shutdown() to signal the thread and join connection_thread so
        // run_connection() can exit cleanly before main() returns.
        let handle = std::thread::Builder::new()
            .name("iii-connection".into())
            // Every handler, hook and call this worker serves runs on this
            // thread: it gets the stack a process's main thread has.
            .stack_size(CONNECTION_THREAD_STACK)
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("failed to create iii connection runtime");

                rt.block_on(async move {
                    let otel_active = telemetry::init_otel(otel_config).await;

                    tokio::spawn(run_reporter(iii.clone()));
                    iii.run_connection(rx).await;
                    // A fatal rejection also ends the loop, and the worker is no
                    // longer live. After a shutdown there is nothing left to take.
                    iii.inner.marker.lock_or_recover().take();

                    if otel_active {
                        telemetry::shutdown_otel().await;
                    }
                });
            })
            .expect("failed to spawn iii connection thread");

        *self.inner.connection_thread.lock_or_recover() = Some(handle);
    }

    /// Shutdown the III client and wait for the connection thread to finish.
    ///
    /// This stops the connection loop, sends a shutdown signal, and joins
    /// the background connection thread. OpenTelemetry is flushed inside the
    /// connection thread before it exits. The client leaves the clients of
    /// the process: out of a handler, [`current_client`](crate::current_client)
    /// no longer gives it. A handler of it that still runs (or a task it
    /// spawned with [`scope`](crate::scope)) keeps it.
    ///
    /// # Examples
    /// ```rust,no_run
    /// # use iii_sdk::{register_worker, InitOptions};
    /// # let worker = register_worker("ws://localhost:49134", InitOptions::default());
    /// worker.shutdown();
    /// ```
    pub fn shutdown(&self) {
        self.leave_process();
        self.inner.running.store(false, Ordering::SeqCst);
        // reports still buffered will never go out: counted as INACTIVE
        self.inner.reporter.close();
        self.inner.registration_changed.notify_waiters();
        let _ = self.inner.outbound.send(Outbound::Shutdown);
        self.set_connection_state(IIIConnectionState::Disconnected);
        self.inner.marker.lock_or_recover().take();

        if let Some(handle) = self.inner.connection_thread.lock_or_recover().take() {
            let _ = handle.join();
        }
    }

    /// Shutdown the III client.
    ///
    /// This stops the connection loop and sends a shutdown signal, but it
    /// does not join `connection_thread`. The client leaves the clients of
    /// the process, as with [`shutdown`](Self::shutdown).
    ///
    /// This method returns without waiting for `run_connection()` to finish,
    /// making it safe to call from an async context without stalling the
    /// executor; [`shutdown`](Self::shutdown) blocks and joins the thread.
    /// The OpenTelemetry flush (`telemetry::shutdown_otel()`) still runs inside the connection thread
    /// after `run_connection()` returns, so it may not complete unless
    /// [`shutdown`](Self::shutdown) is used to join the thread.
    ///
    /// # Examples
    /// ```rust,no_run
    /// # use iii_sdk::{register_worker, InitOptions};
    /// # async fn docs() {
    /// # let worker = register_worker("ws://localhost:49134", InitOptions::default());
    /// worker.shutdown_async().await;
    /// # }
    /// ```
    pub async fn shutdown_async(&self) {
        self.leave_process();
        self.inner.running.store(false, Ordering::SeqCst);
        // reports still buffered will never go out: counted as INACTIVE
        self.inner.reporter.close();
        self.inner.registration_changed.notify_waiters();
        let _ = self.inner.outbound.send(Outbound::Shutdown);
        self.set_connection_state(IIIConnectionState::Disconnected);
        self.inner.marker.lock_or_recover().take();
    }

    #[cfg(test)]
    fn register_function_inner(
        &self,
        message: RegisterFunctionMessage,
        handler: Option<PayloadHandler>,
    ) -> FunctionRef {
        self.register_function_parts(RegistrationParts {
            message,
            handler,
            local_dispatch: true,
            trace_payloads: None,
            trace_error_details: true,
        })
    }

    fn register_function_parts(&self, parts: RegistrationParts) -> FunctionRef {
        let RegistrationParts {
            mut message,
            handler,
            local_dispatch,
            trace_payloads,
            trace_error_details,
        } = parts;
        let id = message.id.clone();
        if id.trim().is_empty() {
            panic!("id is required");
        }
        // iii fx: the function's entry of `interface.json`. The file is the
        // only source; a reconnect sends this same message again.
        let (effects, warning) = self.inner.interface.effects(&id);
        if let Some(warning) = warning {
            tracing::warn!("{warning}");
        }
        message.effects = effects;
        // The schemas: the options, then the handler's types (both merged in
        // `into_parts`), then the entry of `interface.json`. A `null` left
        // here means neither the options nor the types gave a schema.
        message.request_format = message.request_format.take().filter(|s| !s.is_null());
        message.response_format = message.response_format.take().filter(|s| !s.is_null());
        if message.request_format.is_none() || message.response_format.is_none() {
            let (request, response) = self.inner.interface.schemas(&id);
            message.request_format = message.request_format.take().or(request);
            message.response_format = message.response_format.take().or(response);
        }
        let function_policy = message
            .request_format
            .as_ref()
            .is_some_and(crate::payload_function_ref::schema_marks_function_ref);
        // The engine refuses a policy on an HTTP invocation; fail here, not in the logs.
        if function_policy && message.invocation.is_some() {
            panic!("Function policy is not supported for external HTTP invocations");
        }
        let new_entry = |deliver: Option<Arc<dyn ErasedDeliverHook>>, matching: Option<Match>| {
            Arc::new(
                FunctionEntry::new(
                    id.clone(),
                    message.declares_v2(),
                    handler.is_some(),
                    local_dispatch && !function_policy,
                    deliver,
                    matching.map(Matcher::new),
                )
                .with_function_policy(function_policy)
                .with_trace_payloads(trace_payloads.clone())
                .with_trace_error_details(trace_error_details),
            )
        };
        // After the hello of an engine with `fx.publication.v1` the
        // registration goes out only with a `publication_id`: it must fit
        // with one.
        let mut tagged = message.to_message();
        if let Message::RegisterFunction { publication_id, .. } = &mut tagged {
            *publication_id = Some(Uuid::nil());
        }
        let envelope = match Self::prepare_envelope(&tagged)
            .and_then(|_| Self::prepare_envelope(&message.to_message()))
        {
            Ok(envelope) => envelope,
            Err(error) => {
                tracing::warn!(error = %error, "Function registration rejected locally");
                // A rejected handle must not unregister a previous host of this ID.
                let state = new_entry(None, None);
                return FunctionRef {
                    id,
                    unregister_fn: Arc::new(|| {}),
                    state,
                    iii: self.clone(),
                };
            }
        };
        let (state, envelope) = {
            // The match and deliver hooks are read and the entry filed under
            // the hook store's lock: a hook set meanwhile reaches the entry.
            let hooks = self.inner.hooks.lock();
            let state = new_entry(hooks.deliver(&id), hooks.matching(&id));
            let mut funcs = self.inner.functions.lock_or_recover();
            match funcs.entry(id.clone()) {
                std::collections::hash_map::Entry::Occupied(_) => {
                    panic!("function id '{}' already registered", id);
                }
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(RemoteFunctionData {
                        message,
                        handler,
                        observe: state.clone(),
                    });
                }
            }
            // Decided under the functions lock: either the hello's replay
            // (which reads the map under it) finds the entry, or this sees
            // the hello.
            let envelope = self.registration_envelope(&state, envelope);
            (state, envelope)
        };
        if let Some(envelope) = envelope {
            let _ = self.send_prepared(envelope);
        }

        let iii = self.clone();
        let registered = state.clone();
        let unregister_fn = Arc::new(move || {
            let mut functions = iii.functions();
            if !functions
                .get(&registered.id)
                .is_some_and(|data| Arc::ptr_eq(&data.observe, &registered))
            {
                return;
            }
            iii.inner
                .registration_replies
                .lock_or_recover()
                .retire(&registered);
            let removed = functions.remove(&registered.id);
            // Only the connection its registration went out on has it. Under
            // the functions lock, as `send_ws` decides that write: it went
            // out before this, or it never does. Queued before a replacement.
            let epoch = iii.connection_epoch();
            if registered.sent_on(epoch) {
                iii.send_unregistration(&registered.id, epoch);
            }
            drop(functions);
            iii.inner.registration_changed.notify_waiters();
            registered.release();
            registered.enqueue(&iii, HookOp::Reset { last: true });
            iii.reporter().discard(&registered.id);
            drop(removed);
        });

        // No observer of it is acked before this returns.
        state.open();
        FunctionRef {
            id,
            unregister_fn,
            state,
            iii: self.clone(),
        }
    }

    /// Sends a function's `registerfunction` on the current connection; see
    /// [`registration_envelope`](Self::registration_envelope).
    fn send_registration(&self, entry: &Arc<FunctionEntry>, envelope: PreparedEnvelope) {
        if let Some(envelope) = self.registration_envelope(entry, envelope) {
            let _ = self.send_prepared(envelope);
        }
    }

    /// The `registerfunction` of `entry` to send now, if any. It goes out
    /// once per connection and only after that connection's hello: before
    /// it, the hello's replay sends it. One that needs `observe.v2` stays
    /// unregistered on an engine without it. A policy-bearing one is
    /// decided by `send_ws`, by what the hello said the engine takes.
    fn registration_envelope(
        &self,
        entry: &Arc<FunctionEntry>,
        mut envelope: PreparedEnvelope,
    ) -> Option<PreparedEnvelope> {
        let epoch = self.connection_epoch();
        if self.inner.hello_epoch.load(Ordering::SeqCst) != epoch {
            return None;
        }
        envelope.registration = Some(Box::new(RegistrationFrame {
            entry: entry.clone(),
            epoch,
            admitted: false,
        }));
        if entry.function_policy {
            return Some(envelope);
        }
        match self.inner.engine_features.load(Ordering::SeqCst) {
            // the connection dropped since
            ENGINE_FEATURES_UNKNOWN => None,
            ENGINE_WITH_OBSERVE_V2 if entry.needs_v2() => {
                entry.mark_sent(epoch).then(|| envelope.v2_registration())
            }
            _ if entry.needs_v2() => {
                self.warn_unsupported(vec![entry.id.clone()]);
                None
            }
            _ => entry.mark_sent(epoch).then_some(envelope),
        }
    }

    /// A deliver or match hook was just set on a registered function, or
    /// removed: a function that needs `observe.v2` and whose registration
    /// went to an engine without it is withdrawn there and released here, and
    /// an unregistered one that does not need it is registered. Until this
    /// connection's engine said what it supports, its `workerregistered`
    /// decides.
    pub(crate) fn reconcile_registration(&self, entry: &Arc<FunctionEntry>) {
        let features = self.inner.engine_features.load(Ordering::SeqCst);
        if features == ENGINE_FEATURES_UNKNOWN {
            return;
        }
        if entry.sent_on(self.connection_epoch()) {
            if entry.needs_v2() && features != ENGINE_WITH_OBSERVE_V2 {
                self.withdraw_registration(entry);
                self.warn_unsupported(vec![entry.id.clone()]);
            }
            return;
        }
        let message = match self.functions().get(&entry.id) {
            Some(data) if Arc::ptr_eq(&data.observe, entry) => data.message.to_message(),
            _ => return,
        };
        match Self::prepare_envelope(&message) {
            Ok(envelope) => self.send_registration(entry, envelope),
            Err(error) => tracing::warn!(error = %error, "registration rejected locally"),
        }
    }

    /// Register a function with the engine.
    ///
    /// Argument order matches the Node and Python SDKs:
    /// `(id, registration)`.
    ///
    /// # Arguments
    /// * `id` - Unique identifier for the function.
    /// * `registration` - Built via [`RegisterFunction::new`],
    ///   [`RegisterFunction::new_async`], or [`RegisterFunction::http`].
    ///   Chain `.description(...)`, `.metadata(...)`, `.request_format(...)`,
    ///   `.response_format(...)` as needed.
    ///
    /// # Panics
    /// Panics if `id` is empty or already registered.
    ///
    /// # Examples
    /// ```rust,no_run
    /// use iii_sdk::{register_worker, InitOptions, Error, RegisterFunction};
    /// use serde::{Deserialize, Serialize};
    /// use schemars::JsonSchema;
    ///
    /// #[derive(Deserialize, JsonSchema)]
    /// struct Input { name: String }
    /// #[derive(Serialize, JsonSchema)]
    /// struct Output { message: String }
    ///
    /// async fn greet(input: Input) -> Result<Output, Error> {
    ///     Ok(Output { message: format!("Hello, {}!", input.name) })
    /// }
    ///
    /// let worker = register_worker("ws://localhost:49134", InitOptions::default());
    /// worker.register_function(
    ///     "greetings::greet",
    ///     RegisterFunction::new_async(greet).description("Greets a user"),
    /// );
    /// ```
    ///
    /// Registration metadata stays on the builder, so the no-metadata path remains
    /// clean:
    /// ```rust,no_run
    /// # use iii_sdk::{register_worker, InitOptions, RegisterFunction};
    /// # use serde_json::{json, Value};
    /// # let worker = register_worker("ws://localhost:49134", InitOptions::default());
    /// worker.register_function(
    ///     "orders::create",
    ///     RegisterFunction::new_async(|input: Value| async move { Ok(input) })
    ///         .metadata(json!({"owner": "billing-team", "priority": "high"})),
    /// );
    /// ```
    ///
    /// Untyped handler taking `serde_json::Value`:
    /// ```rust,no_run
    /// # use iii_sdk::{register_worker, InitOptions, RegisterFunction};
    /// # use serde_json::{json, Value};
    /// # let worker = register_worker("ws://localhost:49134", InitOptions::default());
    /// worker.register_function(
    ///     "debug::echo",
    ///     RegisterFunction::new_async(|input: Value| async move { Ok(json!({"echo": input})) }),
    /// );
    /// ```
    ///
    /// HTTP-invoked function:
    /// ```rust,no_run
    /// # #![allow(deprecated)]
    /// # use iii_sdk::{register_worker, InitOptions, RegisterFunction};
    /// # use iii_helpers::http::{HttpInvocationConfig, HttpMethod};
    /// # use std::collections::HashMap;
    /// # let worker = register_worker("ws://localhost:49134", InitOptions::default());
    /// let config = HttpInvocationConfig {
    ///     url: "https://example.com/invoke".into(),
    ///     method: HttpMethod::Post,
    ///     timeout_ms: Some(30_000),
    ///     headers: HashMap::new(),
    ///     auth: None,
    /// };
    /// worker.register_function("ext::lambda", RegisterFunction::http(config));
    /// ```
    pub fn register_function(
        &self,
        id: impl Into<String>,
        registration: RegisterFunction,
    ) -> FunctionRef {
        let mut parts = registration.into_parts();
        parts.message.id = id.into();
        self.register_function_parts(parts)
    }

    /// Call a function: resolves to its result.
    /// <!-- docs:expand-params: CallRequest -->
    ///
    /// The routing behavior depends on the `action` field of the request:
    /// - No action: synchronous, waits for the function to return.
    /// - [`CallAction::Enqueue`]: async via named queue.
    /// - [`CallAction::Void`][]: fire-and-forget.
    ///
    /// A function this worker registered itself runs in-process once the
    /// engine allowed it ("local dispatch", see [`Dispatch`]): same result,
    /// error shape and timeout, and nothing on the wire unless an observer's
    /// filters match the call. A sync handler then runs inline on the
    /// caller's task, where the timeout cannot interrupt it: a sync handler
    /// that can block should be async, or registered with
    /// [`RegisterFunction::local_dispatch(false)`](RegisterFunction::local_dispatch).
    /// [`CallRequest::dispatch`] with [`Dispatch::Remote`]
    /// forces the engine path. Calls made from inside a handler (or a deliver
    /// hook) carry that handler's invocation as their `caller`.
    ///
    /// A request built with [`CallRequest::observer`] calls through that
    /// observer: the engine runs its target with the payload, as given.
    ///
    /// # Examples
    /// ```rust
    /// # use iii_sdk::{CallAction, CallRequest, IIIClient};
    /// # use serde_json::json;
    /// # async fn example(worker: &IIIClient) -> Result<(), iii_sdk::Error> {
    /// // Synchronous
    /// let result = worker
    ///     .call(CallRequest::new("greet", json!({"name": "World"})))
    ///     .await?;
    ///
    /// // Fire-and-forget
    /// worker
    ///     .call(CallRequest {
    ///         function_id: "notify".to_string(),
    ///         payload: json!({}),
    ///         action: Some(CallAction::Void),
    ///         timeout_ms: None,
    ///     })
    ///     .await?;
    ///
    /// // Enqueue (the queue must be declared in the queue worker's
    /// // queue_configs)
    /// let receipt = worker
    ///     .call(CallRequest {
    ///         function_id: "iii::durable::publish".to_string(),
    ///         payload: json!({"topic": "test"}),
    ///         action: Some(CallAction::Enqueue { queue: "test".to_string() }),
    ///         timeout_ms: None,
    ///     })
    ///     .await?;
    ///
    /// // Metadata
    /// worker
    ///     .call(
    ///         CallRequest::new("audit::write", json!({"event": "checkout"}))
    ///             .metadata(json!({"tenant": "acme"}))
    ///             .action(CallAction::Void),
    ///     )
    ///     .await?;
    ///
    /// # Ok(())
    /// # }
    /// ```
    pub async fn call(&self, request: impl Into<CallRequestWithMetadata>) -> Result<Value, Error> {
        let request = request.into();
        let deadline = tokio::time::Instant::now()
            + Duration::from_millis(request.request.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS));
        // Boxed, and so of a type without the steps of a call in it: they are
        // some 30 futures one in another, and the compiler proved each `Send`
        // again in every function that calls.
        let call: std::pin::Pin<Box<dyn Future<Output = Result<Value, Error>> + Send + '_>> =
            Box::pin(self.call_until(request, deadline));
        call.await
    }

    pub(crate) async fn call_until(
        &self,
        request: CallRequestWithMetadata,
        deadline: tokio::time::Instant,
    ) -> Result<Value, Error> {
        let CallRequestWithMetadata {
            request: req,
            metadata,
            namespace,
            dispatch,
            observer,
        } = request;
        // `null` metadata is no metadata, local or routed (decision 54).
        let metadata = metadata.filter(|metadata| !metadata.is_null());
        let mut req = req;

        // R9: a queued job can run after its pipes expired, and a retry
        // cannot read a stream again. Refused before anything is sent.
        if matches!(req.action, Some(CallAction::Enqueue { .. }))
            && crate::streams::contains_stream(&req.payload)
        {
            crate::streams::release(&req.payload);
            return Err(crate::streams::enqueue_rejection());
        }
        // One stream twice is refused the same way on every path.
        if let Err(error) = crate::streams::check_sent_once(&req.payload) {
            crate::streams::release(&req.payload);
            return Err(error);
        }
        if metadata
            .as_ref()
            .is_some_and(crate::streams::has_placeholder)
        {
            crate::streams::release(&req.payload);
            metadata.iter().for_each(crate::streams::release);
            return Err(Error::Runtime(
                "a stream cannot travel in metadata: put it in the payload".into(),
            ));
        }
        // Through an observer, its target's metadata is the observer's:
        // refused before anything is sent, so no metadata is lost on the way
        // (decision 53).
        if observer.is_some() && metadata.is_some() {
            crate::streams::release(&req.payload);
            return Err(Error::Handler(OBSERVER_CALL_METADATA.to_string()));
        }
        // Engine-owned builtins always live in `default`. Other implicit calls
        // stay in the caller's namespace. An explicit request namespace wins.
        // A call through an observer names none: the engine routes it.
        let namespace = match observer {
            Some(_) => None,
            None => match invocation_namespace(
                namespace,
                self.namespace(),
                &req.function_id,
                "CallRequest.namespace",
            ) {
                Ok(namespace) => namespace,
                Err(error) => {
                    crate::streams::release(&req.payload);
                    return Err(error);
                }
            },
        };
        // Validate before claiming a source or allocating its remote pipe.
        let fx = match crate::context::continuation(self) {
            Ok(fx) => fx,
            Err(error) => {
                crate::streams::release(&req.payload);
                return Err(error);
            }
        };
        if let Some(error) = self.fatal_error() {
            crate::streams::release(&req.payload);
            return Err(error);
        }
        // Local dispatch: a function this worker hosts, confirmed by the
        // engine, runs in-process. `enqueue` keeps its queue receipt, and a
        // call nested too deep in local calls (a function recursing into
        // itself) goes through the engine rather than deeper into the stack.
        // An inherited FX scope also needs the engine's policy check.
        if observer.is_none()
            && fx.is_none()
            && dispatch == Dispatch::Auto
            && !matches!(req.action, Some(CallAction::Enqueue { .. }))
            && crate::context::local_depth() < crate::dispatch::MAX_LOCAL_DEPTH
        {
            if let Some((handler, entry)) =
                self.local_target(&req.function_id, namespace.as_deref())
            {
                return self.invoke_local(handler, entry, req, metadata).await;
            }
        }

        // Streams in the payload: each gets a pipe, its ref takes its place,
        // and the call resolves once every sink it passed got its stream.
        // A void call does not wait: its pumps run on their own.
        let detach = matches!(req.action, Some(CallAction::Void));
        let policy = if observer.is_none()
            && namespace.as_deref().is_none_or(|target| {
                target
                    == self
                        .namespace()
                        .as_deref()
                        .unwrap_or(crate::protocol::DEFAULT_NAMESPACE)
            }) {
            self.function_entry(&req.function_id)
                .filter(|entry| entry.function_policy)
        } else {
            None
        };
        let mut pumps = crate::streams::prepare_until(self, &mut req.payload, deadline).await?;
        let (caller, observe_depth) = self.outgoing_caller();
        let result = self
            .invoke_remote(
                RemoteCall {
                    function_id: req.function_id,
                    payload: req.payload,
                    action: req.action,
                    deadline,
                    policy,
                    metadata,
                    namespace,
                    caller,
                    observe_depth,
                    activation: observer.map(|observer_id| Activation {
                        observer_id,
                        activation_id: None,
                    }),
                },
                &mut pumps,
            )
            .await;
        pumps.settle(result, detach, deadline).await
    }

    /// Creates a pipe on the engine and returns both ends: send one in a
    /// call payload (or a handler result) and use the other here. This
    /// worker owns the pipe: it must stay connected until the other side
    /// attached, or the engine aborts it.
    ///
    /// Most code does not need it: an [`InputStream`](crate::InputStream)
    /// built with `from_reader`/`from_stream`/`from_bytes`, or an
    /// [`OutputStream`](crate::OutputStream) built with `to_writer`, put in a
    /// payload gets its pipe from the SDK.
    ///
    /// ```rust,no_run
    /// # use iii_sdk::{CallRequest, IIIClient};
    /// # use serde_json::json;
    /// # async fn demo(iii: &IIIClient) -> Result<(), iii_sdk::Error> {
    /// let pipe = iii.pipe().await?;
    /// let call = iii.call(CallRequest::new(
    ///     "files::process",
    ///     json!({ "filename": "report.csv", "body": pipe.input }),
    /// ));
    /// let upload = async {
    ///     pipe.output.write(b"id,total\n1,10\n").await?;
    ///     pipe.output.close().await
    /// };
    /// let (result, ()) = tokio::try_join!(call, upload)?;
    /// # Ok(()) }
    /// ```
    pub async fn pipe(&self) -> Result<crate::Pipe, Error> {
        crate::streams::pipe(self).await
    }

    /// [`call`](Self::call) under its 0.25 name.
    #[deprecated(since = "0.26.0", note = "use call")]
    pub async fn trigger(
        &self,
        request: impl Into<CallRequestWithMetadata>,
    ) -> Result<Value, Error> {
        self.call(request).await
    }

    fn removed_policy_registration() -> Error {
        Error::Remote {
            code: "function_not_found".into(),
            message:
                "The owned policy-bearing registration was removed before the call could be sent"
                    .into(),
            stacktrace: None,
            details: None,
        }
    }

    fn owns_registration(&self, entry: &Arc<FunctionEntry>) -> bool {
        self.functions()
            .get(&entry.id)
            .is_some_and(|data| Arc::ptr_eq(&data.observe, entry))
    }

    fn policy_reply(entry: &FunctionEntry, epoch: u64) -> Option<Result<(Uuid, String), Error>> {
        entry.policy_reply_on(epoch).map(|reply| {
            reply.map_err(|code| Error::Remote {
                code,
                message: "The engine rejected the owned policy-bearing registration".into(),
                stacktrace: None,
                details: None,
            })
        })
    }

    /// Wait for the engine to accept this exact publication on its socket.
    async fn await_policy_registration(
        &self,
        entry: &Arc<FunctionEntry>,
        namespace: Option<&str>,
        deadline: tokio::time::Instant,
    ) -> Result<(u64, Uuid, String), Error> {
        loop {
            let notified = self.inner.registration_changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(error) = self.fatal_error() {
                return Err(error);
            }
            if !self.is_running() {
                return Err(Error::NotConnected);
            }
            if !self.owns_registration(entry) {
                return Err(Self::removed_policy_registration());
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(Error::Timeout);
            }
            let epoch = self.connection_epoch();
            if self.is_connected()
                && self.inner.engine_features.load(Ordering::SeqCst) != ENGINE_FEATURES_UNKNOWN
            {
                if self
                    .inner
                    .registration_replies
                    .lock_or_recover()
                    .namespace()
                    != namespace.unwrap_or(crate::protocol::DEFAULT_NAMESPACE)
                {
                    return Err(Error::NotConnected);
                }
                if !self.inner.engine_function_policy.load(Ordering::Acquire)
                    || (entry.needs_v2() && !self.engine_observes_v2())
                {
                    return Err(Error::Remote {
                        code: "UNSUPPORTED".into(),
                        message: "Engine does not support this function's registration".into(),
                        stacktrace: None,
                        details: None,
                    });
                }
                if let Some(reply) = Self::policy_reply(entry, epoch) {
                    return reply.map(|(token, id)| (epoch, token, id));
                }
            }
            tokio::time::timeout_at(deadline, notified)
                .await
                .map_err(|_| Error::Timeout)?;
        }
    }

    /// Sends an invocation through the engine and waits for its result (or
    /// its queue receipt). Ordinary `void` calls return on enqueue; a
    /// policy-dependent `void` waits for the guarded write, not a wire reply.
    async fn invoke_remote(
        &self,
        call: RemoteCall,
        pumps: &mut crate::streams::Pumps,
    ) -> Result<Value, Error> {
        crate::context::continuation(self)?;
        let RemoteCall {
            mut function_id,
            payload,
            action,
            deadline,
            policy,
            metadata,
            namespace,
            caller,
            observe_depth,
            activation,
        } = call;
        if let Some(error) = self.fatal_error() {
            return Err(error);
        }
        let is_void = matches!(action, Some(CallAction::Void));
        let registration = match policy {
            Some(entry) => {
                let (epoch, token, effective_id) = self
                    .await_policy_registration(&entry, namespace.as_deref(), deadline)
                    .await?;
                function_id = effective_id;
                Some(PolicyPublication {
                    token,
                    entry,
                    epoch,
                    void_receipt: is_void.then(Uuid::new_v4),
                })
            }
            None => None,
        };
        if tokio::time::Instant::now() >= deadline {
            return Err(Error::Timeout);
        }
        let fx_context = crate::context::continuation(self)?.map(|binding| binding.reference);
        let (traceparent, baggage) = inject_trace_headers();
        let response_id = if is_void {
            registration
                .as_ref()
                .and_then(|publication| publication.void_receipt)
        } else {
            Some(Uuid::new_v4())
        };
        let response = response_id.map(|id| {
            let (tx, rx) = oneshot::channel();
            let pending = &self.inner.pending;
            pending.lock_or_recover().insert(id, tx);
            (PendingCall { id, pending }, rx)
        });
        // A fatal rejection may have drained `pending` before insertion.
        if let Some(error) = self.fatal_error() {
            return Err(error);
        }
        self.send_message_for_call(
            Message::InvokeFunction {
                publication_id: None,
                fx_context,
                invocation_id: if is_void { None } else { response_id },
                function_id,
                data: payload,
                traceparent,
                baggage,
                action,
                metadata,
                namespace,
                caller,
                observe_depth,
                activation,
            },
            registration,
            Some(deadline),
        )?;
        pumps.mark_dispatched();
        let Some((_pending, rx)) = response else {
            return Ok(Value::Null);
        };
        match tokio::time::timeout_at(deadline, rx).await {
            Ok(Ok(result)) => result.and_then(Payload::into_value),
            Ok(Err(_)) => Err(Error::NotConnected),
            Err(_) => Err(Error::Timeout),
        }
    }

    /// Get the current connection state.
    ///
    /// # Examples
    /// ```rust,no_run
    /// # use iii_sdk::{register_worker, InitOptions};
    /// # use iii_sdk::runtime::IIIConnectionState;
    /// # let worker = register_worker("ws://localhost:49134", InitOptions::default());
    /// if worker.get_connection_state() != IIIConnectionState::Connected {
    ///     eprintln!("engine not reachable yet");
    /// }
    /// ```
    pub fn get_connection_state(&self) -> IIIConnectionState {
        *self.inner.connection_state.lock_or_recover()
    }

    /// Whether the engine on the current connection supports observe: it
    /// advertised `observe.v1` in its `WorkerRegistered`. `None` until that
    /// arrives, before the first connection and again while reconnecting.
    ///
    /// Without it, `observe()` fails with `UNSUPPORTED` and the hooks of this
    /// worker's functions never run; a worker can keep a fallback for older
    /// engines when this is `Some(false)`. Pair it with
    /// [`on_engine_supports_observe`](Self::on_engine_supports_observe) to
    /// follow changes across reconnects.
    ///
    /// # Examples
    /// ```rust,no_run
    /// # use iii_sdk::{register_worker, InitOptions};
    /// # let worker = register_worker("ws://localhost:49134", InitOptions::default());
    /// if worker.engine_supports_observe() == Some(false) {
    ///     eprintln!("engine without observe: keeping the fallback");
    /// }
    /// ```
    pub fn engine_supports_observe(&self) -> Option<bool> {
        match self.inner.engine_features.load(Ordering::SeqCst) {
            ENGINE_WITH_OBSERVE | ENGINE_WITH_OBSERVE_V2 => Some(true),
            ENGINE_WITHOUT_OBSERVE => Some(false),
            _ => None,
        }
    }

    /// Calls `listener` with the engine's observe support (see
    /// [`engine_supports_observe`](Self::engine_supports_observe)) when it
    /// becomes known and whenever a later connection's `WorkerRegistered`
    /// changes it (an engine upgraded or rolled back between reconnects).
    /// Not called for a reconnect to an engine that says the same, nor while
    /// reconnecting (the value is unknown then, not changed).
    ///
    /// A listener is called with the current value right away when it is
    /// known; one added while it is not (before the first connection,
    /// while reconnecting) hears it from the next `WorkerRegistered`, the
    /// same value or not. Either way it sees every value from the current
    /// one on, in order. Listeners run on the same thread as
    /// [`ObserverHandle::on_state_change`](crate::ObserverHandle::on_state_change)
    /// listeners, never on the connection's read loop: one may call the
    /// client.
    ///
    /// # Examples
    /// ```rust,no_run
    /// # use iii_sdk::{register_worker, InitOptions};
    /// # let worker = register_worker("ws://localhost:49134", InitOptions::default());
    /// let listener = worker.on_engine_supports_observe(|observe| {
    ///     if !observe {
    ///         eprintln!("engine without observe: registering the fallback");
    ///     }
    /// });
    /// // later
    /// listener.unsubscribe();
    /// ```
    pub fn on_engine_supports_observe<F>(&self, listener: F) -> ObserveSupportListener
    where
        F: Fn(bool) + Send + Sync + 'static,
    {
        let call: ObserveSupportFn = Arc::new(listener);
        let active = Arc::new(AtomicBool::new(true));
        let mut support = self.inner.observe_support.lock_or_recover();
        // read under the lock: `on_engine_features` stores the value before
        // taking it, so a change either shows here or finds `heard` stale
        let current = self.engine_supports_observe();
        let id = support.next_id;
        support.next_id += 1;
        support.listeners.push(SupportListener {
            id,
            active: active.clone(),
            heard: current,
            call: call.clone(),
        });
        if let Some(observe) = current {
            ObserveSupport::notify(vec![(active.clone(), call)], observe);
        }
        ObserveSupportListener {
            support: Arc::downgrade(&self.inner.observe_support),
            id,
            active,
        }
    }

    pub(crate) fn set_connection_state(&self, state: IIIConnectionState) {
        let mut current = self.inner.connection_state.lock_or_recover();
        if *current == state {
            return;
        }
        *current = state;
    }

    /// Built from the same snapshot as the upgrade header, never queued across sockets.
    /// Optional `fx` configuration is sent beside `isolation`.
    fn worker_announcement(
        mut metadata: WorkerMetadata,
        fx: Option<&Value>,
    ) -> Result<PreparedEnvelope, Error> {
        let fw = metadata
            .telemetry
            .as_ref()
            .and_then(|t| t.framework.as_deref())
            .unwrap_or("");
        if fw.is_empty() {
            let telem = metadata.telemetry.get_or_insert_with(Default::default);
            telem.framework = Some("iii-rust".to_string());
        }
        let mut value = serde_json::to_value(metadata)?;
        // The protocol features this SDK speaks: the engine pushes
        // observe messages only to a connection that declared them.
        if let Value::Object(map) = &mut value {
            map.insert("features".to_string(), serde_json::json!(SDK_FEATURES));
            if let Some(fx) = fx {
                map.insert("fx".to_string(), fx.clone());
            }
        }
        Self::prepare_envelope(&Message::InvokeFunction {
            publication_id: None,
            fx_context: None,
            invocation_id: None,
            function_id: "engine::workers::register".to_string(),
            data: value,
            traceparent: None,
            baggage: None,
            action: Some(CallAction::Void),
            metadata: None,
            namespace: None,
            caller: None,
            observe_depth: None,
            activation: None,
        })
    }

    // Receive complete JSON messages up to the shared 64 MiB message limit.
    fn receive_config() -> WebSocketConfig {
        WebSocketConfig::default()
            .max_frame_size(Some(MAX_JSON_MESSAGE_BYTES))
            .max_message_size(Some(MAX_JSON_MESSAGE_BYTES))
    }

    fn prepare_outbound(&self, message: &Message) -> Result<PreparedEnvelope, Error> {
        let budget = if matches!(
            message,
            Message::InvokeFunction { .. } | Message::InvocationResult { .. }
        ) {
            self.spare_capacity_budget()
        } else {
            None
        };
        Self::prepare_envelope_with_budget(message, budget, self.engine_observes_v2())
    }

    /// The budget for a call or an answer to keep its buffer's spare bytes,
    /// while connected.
    fn spare_capacity_budget(&self) -> Option<&Arc<AtomicUsize>> {
        (self.get_connection_state() == IIIConnectionState::Connected)
            .then_some(&self.inner.spare_capacity_budget)
    }

    fn prepare_envelope(message: &Message) -> Result<PreparedEnvelope, Error> {
        Self::prepare_envelope_with_budget(message, None, false)
    }

    /// The envelope of `message`. An `invocationresult` too large to send
    /// becomes a `payload_too_large` error answer; to an engine with
    /// `observe.v2` (`observes_v2`), which reads how a routed call is
    /// delivered from it, that answer activates no observer.
    fn prepare_envelope_with_budget(
        message: &Message,
        budget: Option<&Arc<AtomicUsize>>,
        observes_v2: bool,
    ) -> Result<PreparedEnvelope, Error> {
        let payload = serde_json::to_string(message)?;
        let size = payload.len();
        if size <= MAX_JSON_MESSAGE_BYTES {
            let mut envelope =
                PreparedEnvelope::from_json(payload, Self::registration_key(message), budget);
            envelope.before_hello = matches!(message, Message::Pong);
            return Ok(if is_observe_family(message) {
                envelope.observe_family()
            } else {
                envelope
            });
        }
        if let Message::InvocationResult {
            invocation_id,
            function_id,
            delivered,
            ..
        } = message
        {
            return Self::too_large_answer(
                *invocation_id,
                function_id,
                *delivered,
                size,
                observes_v2,
            );
        }
        Err(Self::too_large(size))
    }

    fn too_large(size: usize) -> Error {
        Error::Remote {
            code: "payload_too_large".to_string(),
            message: format!(
                "Serialized JSON envelope is {size} bytes; limit is {MAX_JSON_MESSAGE_BYTES} bytes. Use streams for larger payloads: https://iii.dev/docs/creating-workers/streaming#payload-size"
            ),
            stacktrace: None,
            details: None,
        }
    }

    /// The error answer in place of one of `size` bytes, too large to send:
    /// not the handler's outcome, so it activates no observer. A call the
    /// deliver hook delivered says so; any other matched none.
    fn too_large_answer(
        invocation_id: Uuid,
        function_id: &str,
        delivered: bool,
        size: usize,
        observes_v2: bool,
    ) -> Result<PreparedEnvelope, Error> {
        let (matched, delivered) = match (observes_v2, delivered) {
            (false, _) => (None, false),
            (true, true) => (None, true),
            (true, false) => (Some(Vec::new()), false),
        };
        let error = Self::too_large(size);
        let payload = serde_json::to_string(&Message::InvocationResult {
            invocation_id,
            function_id: function_id.to_string(),
            result: None,
            error: Some(crate::dispatch::error_body(error.clone())),
            traceparent: None,
            baggage: None,
            matched,
            delivered,
        })?;
        if payload.len() > MAX_JSON_MESSAGE_BYTES {
            return Err(error);
        }
        Ok(PreparedEnvelope::from_json(payload, None, None))
    }

    /// Sends the answer of a call whose result is text already: it goes into
    /// the message as it is.
    fn send_text_answer(
        &self,
        invocation_id: Uuid,
        function_id: &str,
        result: &str,
        tail: &AnswerTail<'_>,
    ) -> Result<(), Error> {
        let answer = payload::answer(invocation_id, function_id, result, tail)?;
        let size = answer.len();
        let envelope = if size <= MAX_JSON_MESSAGE_BYTES {
            PreparedEnvelope::from_json(answer, None, self.spare_capacity_budget())
        } else {
            Self::too_large_answer(
                invocation_id,
                function_id,
                tail.delivered,
                size,
                self.engine_observes_v2(),
            )?
        };
        self.send_prepared(envelope)
    }

    pub(crate) fn send_message(&self, message: Message) -> Result<(), Error> {
        self.send_message_for_call(message, None, None)
    }

    fn send_message_for_call(
        &self,
        message: Message,
        registration: Option<PolicyPublication>,
        deadline: Option<tokio::time::Instant>,
    ) -> Result<(), Error> {
        // A stream placeholder is replaced by a pipe ref before a call or a
        // result is sent: one on the wire is a bug.
        debug_assert!(
            !match &message {
                Message::InvokeFunction { data, .. } => crate::streams::has_placeholder(data),
                Message::InvocationResult {
                    result: Some(result),
                    ..
                } => crate::streams::has_placeholder(result),
                _ => false,
            },
            "a stream placeholder reached the wire"
        );
        let mut envelope = match self.prepare_outbound(&message) {
            Ok(envelope) => envelope,
            Err(error) => {
                tracing::warn!(error = %error, "JSON envelope rejected locally");
                return Err(error);
            }
        };
        if let Message::InvokeFunction {
            ref fx_context,
            invocation_id,
            ..
        } = message
        {
            let fx_epoch = if fx_context.is_some() {
                Some(
                    crate::context::continuation(self)?
                        .ok_or(Error::NotConnected)?
                        .epoch,
                )
            } else {
                None
            };
            let policy_epoch = registration.as_ref().map(|publication| publication.epoch);
            let void_receipt = registration
                .as_ref()
                .and_then(|publication| publication.void_receipt);
            if let (Some(policy), Some(fx)) = (policy_epoch, fx_epoch) {
                if policy != fx {
                    return Err(Error::NotConnected);
                }
            }
            envelope.restricted = policy_epoch
                .or(fx_epoch)
                .map(|epoch| (epoch, invocation_id.or(void_receipt)));
        }
        if deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline) {
            return Err(Error::Timeout);
        }
        // Ordinary void returns on enqueue: its caller's elapsed deadline
        // cannot cancel a write it has already been told succeeded.
        let ordinary_void = matches!(
            &message,
            Message::InvokeFunction {
                invocation_id: None,
                ..
            }
        ) && registration.is_none();
        envelope.call_deadline = if ordinary_void { None } else { deadline };
        // Only `call` passes a deadline: its caller waits in `pending`.
        if let (
            Message::InvokeFunction {
                invocation_id: Some(id),
                ..
            },
            true,
        ) = (&message, deadline.is_some())
        {
            envelope.waiting_id = Some(Box::new(*id));
        }
        // Its streams stay the caller's if it is not queued. Looked up now: the
        // receiver, if in this process, can have the call before `enqueue`
        // returns, and the refs are its own from then on.
        let passed_on = match &message {
            Message::InvokeFunction { data, .. } => Some(crate::streams::PassedOn::of(data)),
            _ => None,
        };
        if let Some(publication) = registration {
            let PolicyPublication { entry, epoch, .. } = &publication;
            let functions = self.functions();
            if !functions
                .get(&entry.id)
                .is_some_and(|data| Arc::ptr_eq(&data.observe, entry))
            {
                return Err(Self::removed_policy_registration());
            }
            if *epoch != self.connection_epoch() {
                return Err(Error::NotConnected);
            }
            if Self::policy_reply(entry, *epoch)
                .ok_or(Error::NotConnected)??
                .0
                != publication.token
            {
                return Err(Error::NotConnected);
            }
            envelope.required_policy = Some(Box::new(publication));
            self.enqueue(envelope, true)?;
        } else {
            self.enqueue(envelope, deadline.is_some())?;
        }
        if let Some(passed_on) = passed_on {
            passed_on.transfer();
        }
        Ok(())
    }

    pub(crate) fn send_prepared(&self, envelope: PreparedEnvelope) -> Result<(), Error> {
        self.enqueue(envelope, false)
    }

    fn enqueue(&self, envelope: PreparedEnvelope, require_running: bool) -> Result<(), Error> {
        if !self.inner.running.load(Ordering::SeqCst) {
            if envelope.report_lease.is_some() {
                // a report frame that will never be sent is counted, not lost
                self.inner
                    .reporter
                    .count_frame(envelope.payload.as_str(), observe_codes::INACTIVE);
            }
            return if require_running || envelope.restricted.is_some() {
                Err(Error::NotConnected)
            } else {
                Ok(())
            };
        }

        self.inner
            .outbound
            .send(Outbound::Message(envelope))
            .map_err(|_| Error::NotConnected)
    }

    /// Opens the worker connection; `TCP_NODELAY` is negotiated with the
    /// engine (see `transport::connect`).
    async fn connect_socket(&self, namespace: Option<&str>) -> WsConnectResult {
        use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
        let headers = handshake_headers(self.inner.headers.lock_or_recover().clone());
        let mut request = handshake_request(&self.inner.address, &headers)?;
        let name = crate::protocol::WORKER_NAMESPACE_HEADER;
        // A custom header cannot override the identity this client announces.
        request.headers_mut().remove(name);
        if let Some(namespace) = namespace {
            request
                .headers_mut()
                .insert(name, URL_SAFE_NO_PAD.encode(namespace).parse()?);
        }
        transport::connect(request, Some(Self::receive_config())).await
    }

    async fn run_connection(&self, mut rx: mpsc::UnboundedReceiver<Outbound>) {
        let mut queue: Vec<PreparedEnvelope> = Vec::new();
        // Report frames of a dropped connection, in order, until they are
        // back in the report buffer.
        let mut reports: Vec<PreparedEnvelope> = Vec::new();
        let mut has_connected_before = false;
        let mut first_attempts: u32 = 0;

        while self.inner.running.load(Ordering::SeqCst) {
            let t = *self.inner.timings.lock_or_recover();
            self.set_connection_state(if has_connected_before {
                IIIConnectionState::Reconnecting
            } else {
                IIIConnectionState::Connecting
            });

            // Cap the whole connect (TCP + TLS + WS upgrade): a stalled
            // socket otherwise wedges this loop forever and the worker sits
            // in Reconnecting with zero functions registered engine-side
            // (MOT-3857).
            let metadata = self
                .inner
                .worker_metadata
                .lock_or_recover()
                .clone()
                .unwrap_or_default();
            let connect_result = tokio::time::timeout(
                t.connect_timeout,
                self.connect_socket(metadata.namespace.as_deref()),
            )
            .await;

            match connect_result {
                Ok(Ok((stream, _))) => {
                    tracing::info!(address = %self.inner.address, "iii connected");
                    has_connected_before = true;
                    // A new connection: the engine's features are unknown until
                    // its `WorkerRegistered`, and every function waits for its
                    // `functionregistered` here before its reports go out.
                    self.inner
                        .engine_features
                        .store(ENGINE_FEATURES_UNKNOWN, Ordering::SeqCst);
                    self.next_connection_epoch(metadata.namespace.clone());
                    self.set_connection_state(IIIConnectionState::Connected);
                    let (mut ws_tx, mut ws_rx) = transport::split(stream);

                    // Reconnect: present the previous engine-assigned identity
                    // BEFORE the registration replay so the engine retires the
                    // old connection and the replay lands on a clean slate
                    // instead of racing its cleanup. The token proves we ARE
                    // that worker (ids alone are publicly listable). Sent
                    // directly (not via `queue`) so it never accumulates
                    // across retries.
                    let previous_worker_id = self.inner.worker_id.lock_or_recover().clone();
                    if let Some(previous_worker_id) = previous_worker_id {
                        let reattach_token = self.inner.reattach_token.lock_or_recover().clone();
                        let reattach = Self::prepare_envelope(&Message::Reattach {
                            previous_worker_id,
                            reattach_token,
                        });
                        let send_result = match reattach {
                            Ok(envelope) => self.send_ws(&mut ws_tx, &envelope).await,
                            Err(error) => Err(error),
                        };
                        if let Err(err) = send_result {
                            tracing::warn!(error = %err, "failed to send reattach; reconnecting");
                            sleep(t.retry_delay).await;
                            continue;
                        }
                    }

                    // Reattach retires the previous socket first. Announce the new
                    // socket's identity before sending any application frames.
                    let announce = match Self::worker_announcement(metadata, self.inner.fx.as_ref())
                    {
                        Ok(frame) => self.send_ws(&mut ws_tx, &frame).await,
                        Err(error) => Err(error),
                    };
                    if let Err(error) = announce {
                        tracing::warn!(%error, "failed to announce worker; reconnecting");
                        sleep(t.retry_delay).await;
                        continue;
                    }

                    self.warn_if_no_hello();

                    // What was queued while disconnected: the frames a dropped
                    // connection left, then the channel. No registration goes
                    // out before this connection's hello (`WorkerRegistered`),
                    // which replays every function; what the user's code made
                    // waits for it, to go out after the registrations.
                    // Observers are replayed once this engine said it supports
                    // them; report frames go back in their buffer, oldest
                    // first.
                    self.inner.hello_frames.lock_or_recover().clear();
                    if Self::drain_outbound(&mut rx, &mut queue) {
                        self.inner.running.store(false, Ordering::SeqCst);
                        self.abandon_reports(&mut queue, &mut reports, &mut rx);
                        Self::close_ws(&mut ws_tx).await;
                        return;
                    }
                    self.hold_observe_frames(&mut queue, &mut reports);
                    self.requeue_reports(&mut reports);
                    let (mut held, mut ready): (Vec<_>, Vec<_>) =
                        queue.drain(..).partition(|envelope| !envelope.before_hello);
                    if let Err(err) = self.flush_queue(&mut ws_tx, &mut ready).await {
                        tracing::warn!(error = %err, "failed to flush queue");
                        held.append(&mut ready);
                        queue = held;
                        sleep(t.retry_delay).await;
                        continue;
                    }

                    let mut should_reconnect = false;
                    let mut waits_for_hello = true;
                    let hello_by = Instant::now() + t.hello_wait;

                    // Keepalive: pings make an idle link produce traffic, and
                    // a frameless idle window means the link is dead even if
                    // our sends still "succeed" (half-open socket: the engine
                    // has already dropped us and unregistered our functions
                    // while we still look Connected — MOT-3857).
                    let mut ping = interval(t.ping_interval);
                    let mut last_rx = Instant::now();

                    while self.inner.running.load(Ordering::SeqCst) && !should_reconnect {
                        tokio::select! {
                            outgoing = rx.recv() => {
                                let shutdown = match outgoing {
                                    Some(Outbound::Message(message))
                                        if waits_for_hello && !message.before_hello =>
                                    {
                                        let mut waiting = vec![message];
                                        self.hold_observe_frames(&mut waiting, &mut reports);
                                        self.requeue_reports(&mut reports);
                                        held.append(&mut waiting);
                                        false
                                    }
                                    Some(Outbound::Message(message)) => {
                                        queue.push(message);
                                        // What is behind a frame that goes out
                                        // before the hello may have to wait for it.
                                        let shutdown = !waits_for_hello
                                            && Self::take_waiting(&mut rx, &mut queue);
                                        if let Err(err) =
                                            self.flush_queue(&mut ws_tx, &mut queue).await
                                        {
                                            tracing::warn!(error = %err, "send failed; reconnecting");
                                            should_reconnect = true;
                                        }
                                        shutdown
                                    }
                                    Some(Outbound::Shutdown) | None => true,
                                };
                                if shutdown {
                                    self.inner.running.store(false, Ordering::SeqCst);
                                    let _ = self.flush_queue(&mut ws_tx, &mut held).await;
                                    held.append(&mut queue);
                                    self.abandon_reports(&mut held, &mut reports, &mut rx);
                                    Self::close_ws(&mut ws_tx).await;
                                    return;
                                }
                            }
                            incoming = ws_rx.next() => {
                                match incoming {
                                    Some(Ok(frame)) => {
                                        last_rx = Instant::now();
                                        if let Err(err) = self.handle_frame(frame) {
                                            tracing::warn!(error = %err, "failed to handle frame");
                                        }
                                        // After the hello: its registrations, then
                                        // what waited for them.
                                        if self.hello_read() {
                                            let mut ready = std::mem::take(
                                                &mut *self.inner.hello_frames.lock_or_recover(),
                                            );
                                            if waits_for_hello {
                                                waits_for_hello = false;
                                                // A shutdown among them has cleared
                                                // `running`: the loop ends below.
                                                Self::drain_outbound(&mut rx, &mut held);
                                                ready.append(&mut Self::in_made_order(&mut held));
                                            }
                                            if !ready.is_empty() {
                                                if let Err(err) =
                                                    self.flush_queue(&mut ws_tx, &mut ready).await
                                                {
                                                    tracing::warn!(error = %err, "send failed; reconnecting");
                                                    queue.append(&mut ready);
                                                    should_reconnect = true;
                                                }
                                            }
                                        }
                                    }
                                    Some(Err(err)) => {
                                        tracing::warn!(error = %err, "websocket receive error");
                                        should_reconnect = true;
                                    }
                                    None => {
                                        should_reconnect = true;
                                    }
                                }
                            }
                            // No hello: the calls do not wait for ever.
                            _ = sleep_until(hello_by), if waits_for_hello => {
                                waits_for_hello = false;
                                if let Err(err) = self.flush_queue(&mut ws_tx, &mut held).await {
                                    tracing::warn!(error = %err, "send failed; reconnecting");
                                    should_reconnect = true;
                                }
                            }
                            _ = sleep_until(last_rx + t.idle_timeout) => {
                                tracing::warn!(
                                    idle_timeout = ?t.idle_timeout,
                                    "no frames from engine within idle window; forcing reconnect"
                                );
                                should_reconnect = true;
                            }
                            _ = ping.tick() => {
                                // Bounded like every send: an unbounded await
                                // here wedges the whole select loop on a full
                                // TCP window (see send_ws).
                                let ping_send = ws_tx.send(WsMessage::Ping(Default::default()));
                                match tokio::time::timeout(t.idle_timeout, ping_send).await {
                                    Ok(Ok(())) => {}
                                    Ok(Err(err)) => {
                                        tracing::warn!(error = %err, "keepalive ping failed; reconnecting");
                                        should_reconnect = true;
                                    }
                                    Err(_) => {
                                        tracing::warn!("keepalive ping timed out; reconnecting");
                                        should_reconnect = true;
                                    }
                                }
                            }
                        }
                    }

                    if !should_reconnect {
                        // Stopping: the calls that waited go out first.
                        let _ = self.flush_queue(&mut ws_tx, &mut held).await;
                    }
                    // Frames still waiting for a hello wait for the next one.
                    held.append(&mut queue);
                    queue = held;
                    if should_reconnect {
                        // The link is gone now, not after the retry delay:
                        // reports wait in their buffer instead of queueing
                        // behind a dead socket, and every function waits for
                        // its confirmation on the next connection.
                        self.set_connection_state(IIIConnectionState::Reconnecting);
                        self.next_connection_epoch(None);
                        self.inner
                            .engine_features
                            .store(ENGINE_FEATURES_UNKNOWN, Ordering::SeqCst);
                    }
                }
                Ok(Err(err)) => {
                    tracing::warn!(error = %err, "failed to connect; retrying");
                }
                Err(_) => {
                    tracing::warn!(
                        connect_timeout = ?t.connect_timeout,
                        "connect attempt timed out; retrying"
                    );
                }
            }

            if self.inner.running.load(Ordering::SeqCst) {
                // Before the first connection the engine is usually still
                // starting (a worker spawned beside it): try again soon, then
                // back off to `retry_delay`.
                let delay = if has_connected_before {
                    t.retry_delay
                } else {
                    first_attempts = first_attempts.saturating_add(1);
                    t.retry_delay.min(
                        FIRST_RETRY_DELAY.saturating_mul(2u32.saturating_pow(first_attempts - 1)),
                    )
                };
                sleep(delay).await;
            }
        }
        // stopped (shutdown or a fatal rejection)
        self.abandon_reports(&mut queue, &mut reports, &mut rx);
    }

    /// The worker stopped: the report frames it can no longer send, and the
    /// items still buffered, are counted as `INACTIVE`, never dropped
    /// silently.
    fn abandon_reports(
        &self,
        queue: &mut Vec<PreparedEnvelope>,
        reports: &mut Vec<PreparedEnvelope>,
        rx: &mut mpsc::UnboundedReceiver<Outbound>,
    ) {
        rx.close();
        while let Ok(outbound) = rx.try_recv() {
            if let Outbound::Message(envelope) = outbound {
                queue.push(envelope);
            }
        }
        for envelope in queue.drain(..).chain(reports.drain(..)) {
            if let Some(id) = envelope.void_receipt() {
                self.complete_pending_call(id, Err(Error::NotConnected));
            }
            if envelope.report_lease.is_some() {
                self.inner
                    .reporter
                    .count_frame(envelope.payload.as_str(), observe_codes::INACTIVE);
            }
        }
        self.inner.reporter.close();
    }

    /// Logs a warning if this connection's hello (`WorkerRegistered`) has not
    /// come after [`HELLO_WARN_AFTER`]: until it does, no function registers.
    fn warn_if_no_hello(&self) {
        let iii = self.clone();
        let epoch = self.connection_epoch();
        tokio::spawn(async move {
            sleep(HELLO_WARN_AFTER).await;
            if iii.is_running() && iii.connection_epoch() == epoch && !iii.hello_read() {
                tracing::warn!(
                    "the engine sent no WorkerRegistered within {}s of the connection; functions stay unregistered until it does",
                    HELLO_WARN_AFTER.as_secs()
                );
            }
        });
    }

    /// Whether this connection's hello (`WorkerRegistered`) was read.
    fn hello_read(&self) -> bool {
        self.inner.hello_epoch.load(Ordering::SeqCst) == self.connection_epoch()
    }

    /// Empties `frames`, what waited for the hello, in the order the user's
    /// code made it. The hello's replay queued the observes last: each goes
    /// back to its place. The other frames keep their order.
    fn in_made_order(frames: &mut Vec<PreparedEnvelope>) -> Vec<PreparedEnvelope> {
        let mut ordered = Vec::with_capacity(frames.len());
        let (mut observes, others): (Vec<_>, Vec<_>) = frames
            .drain(..)
            .partition(|envelope| envelope.observe_family);
        observes.sort_by_key(|envelope| envelope.order);
        let mut observes = observes.into_iter().peekable();
        for envelope in others {
            while let Some(observe) = observes.next_if(|o| o.order < envelope.order) {
                ordered.push(observe);
            }
            ordered.push(envelope);
        }
        ordered.extend(observes);
        ordered
    }

    /// Returns a stable identity key for a registration message, or `None`
    /// for non-registration messages (invocations, ping/pong, etc.).
    fn registration_key(message: &Message) -> Option<String> {
        match message {
            Message::RegisterFunction { id, .. } => Some(format!("function:{id}")),
            Message::Observe { id, .. } => Some(format!("{OBSERVER_KEY_PREFIX}{id}")),
            _ => None,
        }
    }

    /// Observe messages left over from a previous connection, or made before
    /// the hello of this one, wait for this engine's `WorkerRegistered`:
    /// sent when it advertises observe, dropped otherwise. Leftover `observe`
    /// frames, and registrations that need `observe.v2`, are dropped here:
    /// they are replayed from the maps once the engine said it can take them.
    fn hold_observe_frames(
        &self,
        queue: &mut Vec<PreparedEnvelope>,
        reports: &mut Vec<PreparedEnvelope>,
    ) {
        let mut held = self.inner.held_frames.lock_or_recover();
        let mut held_bytes: usize = held.iter().map(|e| e.payload.len()).sum();
        let mut kept = Vec::with_capacity(queue.len());
        for envelope in queue.drain(..) {
            let replayed = envelope.v2_registration
                || envelope
                    .registration
                    .as_ref()
                    .is_some_and(|frame| frame.entry.function_policy)
                || envelope
                    .registration_key
                    .as_deref()
                    .is_some_and(|key| key.starts_with(OBSERVER_KEY_PREFIX));
            if replayed {
                continue;
            }
            if envelope.report_lease.is_some() {
                reports.push(envelope);
            } else if envelope.observe_family {
                if held.len() < MAX_HELD_FRAMES
                    && held_bytes + envelope.payload.len() <= MAX_HELD_BYTES
                {
                    held_bytes += envelope.payload.len();
                    held.push(envelope);
                } else {
                    tracing::debug!(
                        "too many observe messages held across reconnects; dropping one"
                    );
                }
            } else {
                kept.push(envelope);
            }
        }
        *queue = kept;
    }

    /// Puts the report frames a dropped connection left behind back in the
    /// report buffer, oldest first, to wait for their functions' confirmation
    /// on the new connection. A frame whose write failed is not resent: it
    /// may have reached the engine, and reports are at-most-once. Its items
    /// count as `INACTIVE`.
    fn requeue_reports(&self, reports: &mut Vec<PreparedEnvelope>) {
        let mut frames = Vec::with_capacity(reports.len());
        for mut envelope in reports.drain(..) {
            if envelope.write_failed {
                self.inner
                    .reporter
                    .count_frame(envelope.payload.as_str(), observe_codes::INACTIVE);
            } else {
                // the items' push order, to put them back in their place
                let seqs = envelope
                    .report_lease
                    .as_mut()
                    .map(|lease| std::mem::take(&mut lease.seqs))
                    .unwrap_or_default();
                frames.push((envelope.payload.as_str().to_string(), seqs));
            }
            // the frame's lease is released here, before its items count again
        }
        self.inner.reporter.requeue_frames(
            frames
                .iter()
                .map(|(frame, seqs)| (frame.as_str(), seqs.as_slice())),
        );
    }

    /// Moves everything pending in the outbound channel onto `queue`, in
    /// order. Returns `true` once it reads a shutdown: the caller stops.
    fn drain_outbound(
        rx: &mut mpsc::UnboundedReceiver<Outbound>,
        queue: &mut Vec<PreparedEnvelope>,
    ) -> bool {
        loop {
            match rx.try_recv() {
                Ok(Outbound::Message(message)) => queue.push(message),
                Ok(Outbound::Shutdown) => return true,
                Err(_) => return false,
            }
        }
    }

    /// Moves what already waits in `rx` to `queue`, about as much as one write
    /// takes; `true` when the worker is to stop after it.
    fn take_waiting(
        rx: &mut mpsc::UnboundedReceiver<Outbound>,
        queue: &mut Vec<PreparedEnvelope>,
    ) -> bool {
        let mut bytes: usize = queue.iter().map(|message| message.payload.len()).sum();
        while bytes < MAX_WRITE_BYTES {
            match rx.try_recv() {
                Ok(Outbound::Message(message)) => {
                    bytes += message.payload.len();
                    queue.push(message);
                }
                Ok(Outbound::Shutdown) => return true,
                Err(_) => break,
            }
        }
        false
    }

    /// Sends `queue` in order, without the messages that may no longer go out
    /// ([`admit`](Self::admit)). On failure it keeps what was not sent: first
    /// the message whose write failed, then the ones behind it.
    async fn flush_queue(
        &self,
        ws_tx: &mut WsTx,
        queue: &mut Vec<PreparedEnvelope>,
    ) -> Result<(), Error> {
        let mut done = 0;
        let mut result = Ok(());
        while done < queue.len() && result.is_ok() {
            let waiting = &mut queue[done..];
            let together = if ws_tx.can_hold() {
                Self::fit_one_write(waiting, ws_tx.can_take_back())
            } else {
                1
            };
            let of_these;
            (of_these, result) = match &mut waiting[..together] {
                [message] => {
                    let sent = self.send_ws(ws_tx, message).await;
                    (usize::from(sent.is_ok()), sent)
                }
                messages => self.send_together(ws_tx, messages).await,
            };
            done += of_these;
            if result.is_err() && of_these < together {
                queue[done].write_failed = true;
            }
        }
        queue.drain(..done);
        result
    }

    /// How many messages at the front of `queue`, not empty, go in one write.
    ///
    /// Where a write can't take back what the socket did not take (over TLS),
    /// a message that may still be called off is the first of its write: it is
    /// admitted once everything before it was sent.
    fn fit_one_write(queue: &[PreparedEnvelope], can_take_back: bool) -> usize {
        let mut bytes = 0;
        let fitting = queue.iter().enumerate().take_while(|(at, message)| {
            bytes += message.payload.len();
            bytes <= MAX_WRITE_BYTES && (*at == 0 || can_take_back || !message.may_be_called_off())
        });
        fitting.count().max(1)
    }

    /// Sends messages in one write, each admitted as it is written. Returns
    /// how many at the front it is done with, sent or dropped: when the socket
    /// takes only a part, the rest is taken back, to be admitted again once
    /// the socket has room for it.
    async fn send_together(
        &self,
        ws_tx: &mut WsTx,
        messages: &mut [PreparedEnvelope],
    ) -> (usize, Result<(), Error>) {
        let timeout = self.inner.timings.lock_or_recover().idle_timeout;
        let mut admitted = Vec::with_capacity(messages.len());
        let frames = messages.iter_mut().enumerate().filter_map(|(at, message)| {
            let payload = self.admit(message)?;
            if let Some(frame) = &mut message.registration {
                // Admitted once: taken back, it goes out as it is.
                frame.admitted = true;
                message.payload = payload.clone();
            }
            admitted.push(at);
            Some(WsMessage::Text(payload))
        });
        let (sent, result) = match ws_tx.send_as_one(frames, timeout).await {
            Ok(sent) => (sent, Ok(())),
            Err((sent, error)) => (sent, Err(Self::write_error(error))),
        };
        let done = admitted.get(sent).copied().unwrap_or(messages.len());
        for at in &admitted[..sent] {
            self.settle_void(&messages[*at], Ok(()));
        }
        if let Err(error) = &result {
            // None of them can go out on another connection.
            for message in &messages[done..] {
                self.settle_void(message, Err(error));
            }
        }
        (done, result)
    }

    /// Tells the caller of a policy-dependent `void` call how its write went.
    /// Nothing happens for another message, or when the caller was told.
    fn settle_void(&self, message: &PreparedEnvelope, written: Result<(), &Error>) {
        if let Some(id) = message.void_receipt() {
            let result = written
                .map(|()| Payload::Tree(Value::Null))
                .map_err(Error::clone);
            self.complete_pending_call(id, result);
        }
    }

    fn write_error(error: SendError) -> Error {
        match error {
            SendError::Socket(error) => {
                tracing::debug!(%error, "websocket write failed");
                Error::NotConnected
            }
            SendError::Timeout => {
                tracing::warn!("websocket send timed out; treating link as dead");
                Error::Timeout
            }
        }
    }

    /// Whether `message` may still go out, asked as it is written: its JSON,
    /// a registration's with the publication id it has on this connection.
    /// `None` drops the message, once its caller, if one waits, was told why.
    fn admit(&self, message: &PreparedEnvelope) -> Option<Utf8Bytes> {
        if let Some((epoch, id)) = message.restricted {
            let refusal = if epoch != self.connection_epoch() {
                Some(Error::NotConnected)
            } else if let Some(policy) = &message.required_policy {
                let entry = &policy.entry;
                if !self.is_running() {
                    Some(Error::NotConnected)
                } else if !self.owns_registration(entry) {
                    Some(Self::removed_policy_registration())
                } else {
                    Self::policy_reply(entry, epoch)
                        .unwrap_or(Err(Error::NotConnected))
                        .and_then(|(token, _)| {
                            if token == policy.token {
                                Ok(())
                            } else {
                                Err(Error::NotConnected)
                            }
                        })
                        .err()
                }
            } else {
                None
            };
            if let Some(error) = refusal {
                if let Some(id) = id {
                    self.complete_pending_call(id, Err(error));
                }
                return None;
            }
        }
        if message
            .void_receipt()
            .or(message.waiting_id.as_deref().copied())
            .is_some_and(|id| !self.inner.pending.lock_or_recover().contains_key(&id))
        {
            return None;
        }
        if message
            .call_deadline
            .is_some_and(|deadline| tokio::time::Instant::now() >= deadline)
        {
            return None;
        }
        if message
            .registration
            .as_ref()
            .is_some_and(|frame| frame.epoch != self.connection_epoch())
        {
            // Made for an earlier connection: this one's hello replays it.
            return None;
        }
        if message
            .registration
            .as_ref()
            .is_some_and(|frame| frame.admitted)
        {
            // Its function is marked as sent: an unregistration since then
            // queued its own frame, behind this one.
            return Some(message.payload.clone());
        }
        let policy = message
            .registration
            .as_deref()
            .filter(|frame| frame.entry.function_policy);
        if let Some(RegistrationFrame { entry, .. }) = policy {
            // This runs on the socket loop, which also receives WorkerRegistered.
            // Replayed/racing envelopes cannot authorize a write on a new socket.
            if !self.owns_registration(entry) {
                return None;
            }
            if !self.inner.engine_function_policy.load(Ordering::Acquire) {
                if self.inner.engine_features.load(Ordering::SeqCst) != ENGINE_FEATURES_UNKNOWN {
                    if !entry.is_revoked() {
                        self.release_function(entry);
                    }
                    tracing::warn!(function_id = %entry.id, code = observe_codes::UNSUPPORTED,
                        "Function stays unregistered: the engine must advertise {FEATURE_FX_FUNCTION_POLICY_V1} and {FEATURE_OBSERVE_V1}");
                }
                return None;
            }
            if entry.needs_v2() && !self.engine_observes_v2() {
                self.warn_unsupported(vec![entry.id.clone()]);
                return None;
            }
            if entry.sent_on(self.connection_epoch()) {
                return None;
            }
        }
        // Materialize a stamp only for negotiated registration writes. The
        // common invocation envelope keeps its existing shared bytes.
        let stamped = if let Some(frame) = &message.registration {
            let functions = self.functions();
            let data = functions
                .get(&frame.entry.id)
                .filter(|data| Arc::ptr_eq(&data.observe, &frame.entry))?;
            let stamped = if self.inner.engine_publication.load(Ordering::Acquire) {
                let mut replies = self.inner.registration_replies.lock_or_recover();
                if replies.submitted.contains_key(&frame.entry.id) {
                    return None;
                }
                let token = Uuid::new_v4();
                let mut registration = data.message.to_message();
                if let Message::RegisterFunction { publication_id, .. } = &mut registration {
                    *publication_id = Some(token);
                }
                let envelope = match Self::prepare_envelope(&registration) {
                    Ok(envelope) => envelope,
                    Err(_) => {
                        let epoch = self.connection_epoch();
                        frame.entry.mark_sent(epoch);
                        frame
                            .entry
                            .set_policy_reply(Some((epoch, Err("payload_too_large".into()))));
                        self.inner.registration_changed.notify_waiters();
                        return None;
                    }
                };
                replies.start(&frame.entry, token);
                Some(envelope)
            } else {
                None
            };
            if frame.entry.function_policy {
                // Marked before the write, under the functions lock that an
                // unregistration takes: it sees this write, or stops it.
                frame.entry.set_policy_reply(None);
                frame.entry.mark_sent(self.connection_epoch());
            }
            stamped
        } else {
            None
        };
        Some(stamped.map_or_else(|| message.payload.clone(), |envelope| envelope.payload))
    }

    async fn send_ws(&self, ws_tx: &mut WsTx, message: &PreparedEnvelope) -> Result<(), Error> {
        let Some(payload) = self.admit(message) else {
            return Ok(());
        };
        let idle_timeout = self.inner.timings.lock_or_recover().idle_timeout;
        // The deadline of the call stops a message only above, before its first
        // frame. From here on the message goes out whole: to stop it would take
        // the connection of every other call and function with it. An error
        // closes the socket, so no later frame follows a partial message.
        let mut result = Ok(());
        for frame in outbound_ws_frames(&payload) {
            result = self.send_ws_frame(ws_tx, frame, idle_timeout).await;
            if result.is_err() {
                break;
            }
        }
        self.settle_void(message, result.as_ref().copied());
        result
    }

    /// Ends the connection of a worker that is stopping with a close frame,
    /// so the engine sees it leave instead of a connection reset. Bounded:
    /// a dead link must not hold up shutdown.
    async fn close_ws(ws_tx: &mut WsTx) {
        let _ = tokio::time::timeout(CLOSE_TIMEOUT, ws_tx.close()).await;
    }

    async fn send_ws_frame(
        &self,
        ws_tx: &mut WsTx,
        frame: WsMessage,
        timeout: Duration,
    ) -> Result<(), Error> {
        let error = match tokio::time::timeout(timeout, ws_tx.send(frame)).await {
            Ok(Ok(())) => return Ok(()),
            Ok(Err(error)) => SendError::Socket(error),
            Err(_) => SendError::Timeout,
        };
        ws_tx.fail();
        Err(Self::write_error(error))
    }

    fn handle_frame(&self, frame: WsMessage) -> Result<(), Error> {
        match frame {
            WsMessage::Text(text) => self.handle_message(&text),
            WsMessage::Binary(bytes) => {
                let text = String::from_utf8_lossy(&bytes).to_string();
                self.handle_message(&text)
            }
            _ => Ok(()),
        }
    }

    pub(crate) fn handle_message(&self, payload: &str) -> Result<(), Error> {
        match Carrier::read(payload) {
            Some(Carrier::Invocation(call)) => {
                self.handle_invoke_function(InboundInvocation {
                    publication_id: call.publication_id,
                    namespace: call.namespace,
                    fx_context: call.fx_context,
                    invocation_id: call.invocation_id,
                    function_id: call.function_id,
                    data: Payload::Text(call.data.get().to_string()),
                    traceparent: call.traceparent,
                    baggage: call.baggage,
                    metadata: call.metadata,
                    caller: call.caller,
                    observe_depth: call.observe_depth,
                    activation: call.activation,
                });
                return Ok(());
            }
            Some(Carrier::Outcome(outcome)) => {
                let result = outcome
                    .result
                    .map(|text| Payload::Text(text.get().to_string()));
                self.handle_invocation_result(outcome.invocation_id, result, outcome.error);
                return Ok(());
            }
            None => {}
        }
        let message: Message = serde_json::from_str(payload)?;

        match message {
            Message::InvocationResult {
                invocation_id,
                result,
                error,
                ..
            } => {
                self.handle_invocation_result(invocation_id, result.map(Payload::Tree), error);
            }
            Message::InvokeFunction {
                publication_id,
                fx_context,
                invocation_id,
                function_id,
                data,
                traceparent,
                baggage,
                action: _,
                metadata,
                namespace,
                caller,
                observe_depth,
                activation,
            } => {
                self.handle_invoke_function(InboundInvocation {
                    publication_id,
                    namespace,
                    fx_context,
                    invocation_id,
                    function_id,
                    data: Payload::Tree(data),
                    traceparent,
                    baggage,
                    metadata,
                    caller,
                    observe_depth,
                    activation,
                });
            }
            Message::Ping => {
                let _ = self.send_message(Message::Pong);
            }
            Message::WorkerRegistered {
                worker_id,
                reattach_token,
                features,
            } => {
                tracing::debug!(worker_id = %worker_id, features = ?features, "Worker registered");
                self.update_identity(Some(worker_id.clone()), None);
                *self.inner.worker_id.lock_or_recover() = Some(worker_id);
                *self.inner.reattach_token.lock_or_recover() = reattach_token;
                let v2 = features.iter().any(|f| f == FEATURE_OBSERVE_V2);
                let observe = v2 || features.iter().any(|f| f == FEATURE_OBSERVE_V1);
                self.inner.engine_fx_context.store(
                    features
                        .iter()
                        .any(|f| f == crate::protocol::FEATURE_FX_CONTEXT_V1),
                    Ordering::Release,
                );
                let publication = features
                    .iter()
                    .any(|f| f == crate::protocol::FEATURE_FX_PUBLICATION_V1);
                self.inner
                    .engine_publication
                    .store(publication, Ordering::Release);
                self.inner.engine_function_policy.store(
                    publication
                        && features.iter().any(|f| f == FEATURE_FX_FUNCTION_POLICY_V1)
                        && features.iter().any(|f| f == FEATURE_OBSERVE_V1),
                    Ordering::Release,
                );
                // stored before the replay `on_engine_features` starts
                self.inner.engine_observe_capture.store(
                    features
                        .iter()
                        .any(|f| f == crate::protocol::FEATURE_OBSERVE_CAPTURE),
                    Ordering::SeqCst,
                );
                self.on_engine_features(observe, v2);
                self.inner.registration_changed.notify_waiters();
            }
            Message::FunctionRegistered {
                publication_id,
                id,
                namespace,
                revision,
                local_dispatch,
                observers,
            } => {
                self.warn_legacy_views(&observers);
                if let Some(entry) =
                    self.registration_outcome(publication_id, &id, &namespace, None)
                {
                    let epoch = self.connection_epoch();
                    if entry.sent_on(epoch) {
                        entry.enqueue(
                            self,
                            HookOp::Registered {
                                revocation: entry.revocation(),
                                epoch,
                                namespace,
                                revision,
                                local_dispatch,
                                observers,
                            },
                        );
                    }
                }
            }
            Message::ObserverAdded {
                function_id,
                namespace,
                revision,
                observer,
            } => match self.warned_function_entry(&function_id, std::slice::from_ref(&observer)) {
                // An observer of a registration this connection withdrew:
                // the function stays unregistered.
                Some(entry) if !entry.sent_on(self.connection_epoch()) => {
                    tracing::debug!(function_id = %function_id, "observeradded for a withdrawn registration ignored")
                }
                Some(entry) => entry.enqueue(
                    self,
                    HookOp::Added {
                        namespace,
                        revision,
                        observer,
                    },
                ),
                None => {
                    tracing::debug!(function_id = %function_id, "observeradded for a function no longer registered")
                }
            },
            Message::ObserverRemoved {
                function_id,
                revision,
                id,
                ..
            } => {
                if let Some(entry) = self.function_entry(&function_id) {
                    entry.enqueue(self, HookOp::Removed { revision, id });
                }
            }
            Message::ObserveResult {
                id,
                state,
                error,
                warnings,
            } => {
                // A refusal (`error`) is the handle's final answer: the
                // engine holds no observer for it and ignores its
                // `unobserve`, so nothing more comes for the handle.
                if let Some((entry, refused)) = self.answered_observe(&id, &state) {
                    entry.set_warnings(warnings);
                    if refused {
                        entry.refuse(error.map(ObserverReason::from));
                    } else {
                        self.apply_observer_state(&entry, state, error, None);
                    }
                }
            }
            Message::ObserverStateChanged {
                id,
                state,
                reason,
                fires,
            } => {
                if let Some(entry) = self.answered_state_change(&id, &state) {
                    self.apply_observer_state(&entry, state, reason, Some(fires));
                }
            }
            Message::Unknown => {
                tracing::debug!("ignoring a message type this SDK does not know");
            }
            Message::RegistrationRejected {
                publication_id,
                code,
                namespace,
                worker_name,
                function_id,
                owner_worker_id,
            } => {
                self.handle_registration_rejected(
                    publication_id,
                    code,
                    namespace,
                    worker_name,
                    function_id,
                    owner_worker_id,
                );
            }
            _ => {}
        }

        Ok(())
    }

    /// The first tagged outcome supplies the effective ID. A rejection is
    /// terminal for that attempt (including a later engine revocation).
    fn registration_outcome(
        &self,
        token: Option<Uuid>,
        id: &str,
        namespace: &str,
        refusal: Option<&str>,
    ) -> Option<Arc<FunctionEntry>> {
        let functions = self.functions();
        if !self.inner.engine_publication.load(Ordering::Acquire) {
            return functions
                .get(id)
                .filter(|f| token.is_none() && !f.observe.function_policy)
                .map(|f| f.observe.clone());
        }
        let token = token?;
        let mut replies = self.inner.registration_replies.lock_or_recover();
        if replies.namespace() != namespace {
            return None;
        }
        let publication = replies.by_token.get_mut(&token)?;
        let entry = publication.entry.clone();
        let data = functions.get(&entry.id)?;
        let epoch = self.connection_epoch();
        if !Arc::ptr_eq(&entry, &data.observe)
            || !entry.sent_on(epoch)
            || publication.refused
            || publication
                .effective
                .as_deref()
                .is_some_and(|bound| bound != id)
        {
            return None;
        }
        if refusal.is_none() && data.message.invocation.is_some() {
            return None;
        }
        publication.refused = refusal.is_some();
        if publication.effective.is_none() {
            publication.effective = Some(id.to_owned());
        }
        if refusal.is_none() {
            replies.effective.insert(id.to_owned(), token);
        }
        if entry.function_policy {
            entry.set_policy_reply(Some((
                epoch,
                match refusal {
                    Some(code) => Err(code.to_owned()),
                    None => Ok((token, id.to_owned())),
                },
            )));
            self.inner.registration_changed.notify_waiters();
        }
        Some(entry)
    }

    /// Dispatch a `RegistrationRejected` message by its `code`.
    ///
    /// A worker-name conflict is fatal: the engine has closed the connection
    /// and the SDK must not reconnect into the same collision. A rejection
    /// that names a function (`FUNCTION_NAMESPACE_CONFLICT`,
    /// `INVALID_ARGS_FORMAT`, `UNSUPPORTED`, or a code this SDK does not know)
    /// refuses that one registration: the connection stays open and every
    /// other export keeps serving. A rejection of an unknown code that names
    /// no function is fatal, the safe default.
    fn handle_registration_rejected(
        &self,
        publication_id: Option<Uuid>,
        code: String,
        namespace: String,
        worker_name: Option<String>,
        function_id: Option<String>,
        owner_worker_id: String,
    ) {
        match (code.as_str(), function_id.as_deref()) {
            (WORKER_NAMESPACE_CONFLICT, _) => {
                self.fail_registration_fatal(
                    code,
                    namespace,
                    worker_name,
                    function_id,
                    owner_worker_id,
                );
            }
            (FUNCTION_NAMESPACE_CONFLICT, _) => {
                let id = function_id.as_deref();
                // Another worker hosts it: calls go through the engine to
                // that host, and this worker's observer set is void.
                tracing::warn!(
                    code = %code,
                    namespace = %namespace,
                    function_id = %id.unwrap_or("<unknown>"),
                    owner_worker_id = %owner_worker_id,
                    "function registration rejected: another worker in this namespace already \
                     hosts this function id; the worker keeps serving its other functions"
                );
                if let Some(id) = id {
                    if let Some(entry) =
                        self.registration_outcome(publication_id, id, &namespace, Some(&code))
                    {
                        self.release_function(&entry);
                    }
                }
            }
            (_, Some(id)) => {
                tracing::error!(
                    code = %code,
                    namespace = %namespace,
                    function_id = %id,
                    "function registration rejected ({code}): {id} is not registered; the \
                     worker keeps serving its other functions"
                );
                if let Some(entry) =
                    self.registration_outcome(publication_id, id, &namespace, Some(&code))
                {
                    self.release_function(&entry);
                }
            }
            (_, None) => {
                tracing::error!(
                    code = %code,
                    "registration rejected with a code that names no function; treating as fatal"
                );
                self.fail_registration_fatal(
                    code,
                    namespace,
                    worker_name,
                    function_id,
                    owner_worker_id,
                );
            }
        }
    }

    /// The engine does not host `entry` for this worker: another worker
    /// hosts it, or the engine refused or withdrew its registration. Local
    /// dispatch turns off, its reports are dropped, and the removed hooks run
    /// for the observers it held. A later `functionregistered` starts over.
    fn release_function(&self, entry: &Arc<FunctionEntry>) {
        entry.release();
        self.inner.reporter.discard(&entry.id);
        entry.enqueue(self, HookOp::Reset { last: false });
    }

    /// Record a fatal registration rejection: surface the error, mark the
    /// connection failed, and clear the running flag so the connection loop
    /// exits instead of reconnecting into the same collision.
    fn fail_registration_fatal(
        &self,
        code: String,
        namespace: String,
        worker_name: Option<String>,
        function_id: Option<String>,
        owner_worker_id: String,
    ) {
        let err = Error::RegistrationRejected {
            code,
            namespace,
            worker_name,
            function_id,
            owner_worker_id,
        };
        tracing::error!(error = %err, "worker registration rejected; not reconnecting");
        // Recorded first: a call that starts from here on fails with it
        // (`invoke_remote` checks it once its pending entry is in), and one
        // already waiting is failed below.
        *self.inner.fatal_error.lock_or_recover() = Some(err.clone());
        // Fail every in-flight invocation now with the fatal error, so a
        // `call()` awaiting a response returns `RegistrationRejected`
        // immediately instead of sitting on its oneshot until the invocation
        // timeout elapses. Mirrors Go's `handleRegistrationRejected`.
        let drained: Vec<PendingInvocation> = self
            .inner
            .pending
            .lock_or_recover()
            .drain()
            .map(|(_, sender)| sender)
            .collect();
        for sender in drained {
            let _ = sender.send(Err(err.clone()));
        }
        self.set_connection_state(IIIConnectionState::Failed);
        self.inner.running.store(false, Ordering::SeqCst);
        self.inner.registration_changed.notify_waiters();
    }

    fn handle_invocation_result(
        &self,
        invocation_id: Uuid,
        result: Option<Payload>,
        error: Option<ErrorBody>,
    ) {
        let result = match error {
            Some(error) => Err(Error::Remote {
                code: error.code,
                message: error.message,
                stacktrace: error.stacktrace,
                details: error.details.map(Box::new),
            }),
            None => Ok(result.unwrap_or(Payload::Tree(Value::Null))),
        };
        self.complete_pending_call(invocation_id, result);
    }

    fn complete_pending_call(&self, id: Uuid, result: Result<Payload, Error>) {
        let sender = self.inner.pending.lock_or_recover().remove(&id);
        if let Some(sender) = sender {
            let _ = sender.send(result);
        }
    }

    fn handle_invoke_function(&self, inbound: InboundInvocation) {
        let InboundInvocation {
            publication_id,
            namespace,
            fx_context,
            invocation_id,
            function_id,
            data,
            traceparent,
            baggage,
            metadata,
            caller,
            observe_depth,
            activation,
        } = inbound;
        tracing::debug!(function_id = %function_id, traceparent = ?traceparent, baggage = ?baggage, "Invoking function");

        // An observer activation, or the target's call of a call through an
        // observer, is answered like any call: the answer frees the
        // observer's in-flight slot.
        let lifetime = fx_context.as_ref().map(|_| Arc::new(()));
        let fx =
            fx_context
                .zip(lifetime.as_ref())
                .map(|(reference, owner)| crate::context::FxBinding {
                    reference,
                    epoch: self.connection_epoch(),
                    invocation: Arc::downgrade(owner),
                    client: Arc::downgrade(&self.inner),
                });
        let reply_to = invocation_id;

        // Resolve and capture under the same locks: replacement cannot turn
        // an engine decision for A into a call of B after this point.
        let function = {
            let functions = self.functions();
            let replies = self.inner.registration_replies.lock_or_recover();
            let bound = replies
                .effective
                .get(&function_id)
                .and_then(|t| replies.by_token.get(t));
            let data = if let Some(p) = bound {
                functions
                    .get(&p.entry.id)
                    .filter(|f| Arc::ptr_eq(&p.entry, &f.observe))
            } else {
                functions.get(&function_id)
            };
            let sensitive = publication_id.is_some()
                || fx.is_some()
                || data.is_some_and(|f| f.observe.function_policy);
            let denied = sensitive
                && (!self.inner.engine_publication.load(Ordering::Acquire)
                    || (fx.is_some() && !self.inner.engine_fx_context.load(Ordering::Acquire))
                    || namespace
                        .as_deref()
                        .is_some_and(|ns| ns != replies.namespace())
                    || !bound.is_some_and(|p| {
                        !p.refused
                            && p.entry.sent_on(self.connection_epoch())
                            && data.is_some()
                            && publication_id.is_some()
                            && publication_id.as_ref() == replies.effective.get(&function_id)
                    }));
            if denied {
                Err(("FX_DENIED", "Function publication mismatch"))
            } else if let Some(data) = data {
                data.handler
                    .clone()
                    .map(|h| (h, data.observe.clone()))
                    .ok_or((
                        "function_not_invokable",
                        "Function is HTTP-invoked and cannot be invoked locally",
                    ))
            } else {
                Err(("function_not_found", "Function not found"))
            }
        };

        let (handler, entry) = match function {
            Ok(target) => target,
            Err((code, message)) => {
                tracing::warn!(function_id = %function_id, code, "Invocation: {}", message);

                if let Some(invocation_id) = reply_to {
                    let (resp_tp, resp_bg) = inject_trace_headers();

                    let error = ErrorBody {
                        code: code.into(),
                        message: message.into(),
                        stacktrace: None,
                        details: None,
                    };
                    let result = self.send_message(Message::InvocationResult {
                        invocation_id,
                        function_id,
                        result: None,
                        error: Some(error),
                        traceparent: resp_tp,
                        baggage: resp_bg,
                        matched: (code == "FX_DENIED" && self.engine_observes_v2()).then(Vec::new),
                        delivered: false,
                    });

                    if let Err(err) = result {
                        tracing::warn!(error = %err, "error sending invocation result");
                    }
                }
                return;
            }
        };

        // The current invocation, for calls made by the handler and its
        // deliver hook.
        let ctx = InvocationCtx {
            function_id: function_id.clone(),
            invocation_id: invocation_id
                .map(|id| id.to_string())
                .unwrap_or_else(|| Uuid::new_v4().to_string()),
            caller: caller.map(|caller| *caller),
            activation,
            observe_depth: observe_depth.unwrap_or(0),
            metadata: metadata.clone(),
            traceparent: None,
            baggage: None,
        };
        // An `observe.v2` engine evaluates the call's observers itself, and
        // reads from the answer how the function's hooks delivered it.
        let route = if reply_to.is_some() && self.engine_observes_v2() {
            Route::Routed
        } else {
            Route::Engine
        };

        let iii = self.clone();
        let trace_error_details = entry.trace_error_details();

        tokio::spawn(async move {
            // Extract incoming trace context and create a span for this
            // invocation, so the handler and any outbound calls it makes are
            // linked as children of the caller's trace.
            let parent_cx = iii_helpers::observability::extract_context(
                traceparent.as_deref(),
                baggage.as_deref(),
            );
            let mut answer = iii
                .run_hosted(Hosted {
                    handler,
                    entry,
                    ctx,
                    fx,
                    local_depth: 0,
                    parent_cx,
                    payload: data,
                    route,
                    answered: reply_to.is_some(),
                })
                .await;

            drop(lifetime);
            if let Some(invocation_id) = reply_to {
                // Inject trace context from our span into the response.
                // We briefly attach the otel context (no .await crossing)
                // so inject_traceparent/inject_baggage can read it.
                let (resp_tp, resp_bg) = {
                    let _guard = answer.otel_cx.attach();
                    inject_trace_headers()
                };
                // How the call is delivered: to an engine without
                // `observe.v2` (`Route::Engine`), always `Delivery::Every`.
                let (matched, delivered) = answer.delivery.into_wire();
                let (result, error) = match answer.result {
                    Ok(Payload::Text(result)) => {
                        let tail = AnswerTail {
                            traceparent: resp_tp.as_deref(),
                            baggage: resp_bg.as_deref(),
                            matched: matched.as_deref(),
                            delivered,
                        };
                        // No pumps wait for this answer: `execute` made a tree
                        // of any text that may hold a stream.
                        let sent =
                            iii.send_text_answer(invocation_id, &function_id, &result, &tail);
                        if let Err(error) = sent {
                            tracing::warn!(error = %error, "JSON envelope rejected locally");
                        }
                        return;
                    }
                    Ok(Payload::Tree(value)) => (Some(value), None),
                    Err(body) => (None, Some(body)),
                };
                let sent = iii.send_message(Message::InvocationResult {
                    invocation_id,
                    function_id,
                    result,
                    error,
                    traceparent: resp_tp,
                    baggage: resp_bg,
                    matched,
                    delivered,
                });
                if sent.is_ok() {
                    answer.pumps.mark_dispatched();
                }
            } else {
                match answer.result {
                    // Nobody reads a void call's result.
                    Ok(Payload::Tree(value)) => crate::streams::release(&value),
                    Ok(Payload::Text(_)) => {}
                    Err(body) if trace_error_details => {
                        tracing::warn!(code = %body.code, error = %body.message, "error handling async invocation");
                    }
                    Err(body) => {
                        tracing::warn!(code = %body.code, "error handling async invocation");
                    }
                }
            }
        });
    }

    /// The engine's features on this connection are known: register functions
    /// that needed feature negotiation (or leave them unregistered), replay
    /// the observers (or fail them with `UNSUPPORTED`), and name the hook ids
    /// this worker has not registered.
    fn on_engine_features(&self, observe: bool, v2: bool) {
        self.inner.engine_features.store(
            match (observe, v2) {
                (_, true) => ENGINE_WITH_OBSERVE_V2,
                (true, false) => ENGINE_WITH_OBSERVE,
                (false, false) => ENGINE_WITHOUT_OBSERVE,
            },
            Ordering::SeqCst,
        );
        self.inner
            .engine_observe_last
            .store(observe, Ordering::Relaxed);
        // Before the replay reads the functions: a registration made
        // meanwhile is either in it or sees the hello (send_registration).
        self.inner
            .hello_epoch
            .store(self.connection_epoch(), Ordering::SeqCst);
        self.register_negotiated_functions(v2);
        let epoch = self.connection_epoch();
        let held = std::mem::take(&mut *self.inner.held_frames.lock_or_recover());
        if observe {
            // The `unobserve`s queued while disconnected go out before any
            // `observe`: the engine disposes an earlier observer before it
            // reads the `observe` of a new one under its id.
            for envelope in held {
                let _ = self.send_prepared(envelope);
            }
        } else if !held.is_empty() {
            tracing::debug!(
                frames = held.len(),
                "dropping observe messages queued for an engine without observe"
            );
        }
        let mut observers: Vec<Arc<ObserverEntry>> = {
            // Opened with the snapshot: an observer made from here on goes
            // out at once, and every one made before is in the snapshot.
            let mut book = self.inner.observers.lock_or_recover();
            if observe {
                book.open_epoch = Some(epoch);
            }
            // A handle the engine refused has its final answer.
            book.held
                .values()
                .filter(|entry| !entry.is_refused())
                .cloned()
                .collect()
        };
        // In creation order: the engine announces them to each function's
        // host in the order it receives them.
        observers.sort_unstable_by_key(|entry| entry.seq);
        for entry in observers {
            if observe {
                self.send_observe(&entry, epoch);
            } else {
                Self::fail_unsupported(&entry);
            }
        }
        {
            // each listener that has not heard this value yet: after a
            // change, or added while reconnecting
            let mut support = self.inner.observe_support.lock_or_recover();
            let tell: Vec<(Arc<AtomicBool>, ObserveSupportFn)> = support
                .listeners
                .iter_mut()
                .filter(|listener| listener.heard != Some(observe))
                .map(|listener| {
                    listener.heard = Some(observe);
                    (listener.active.clone(), listener.call.clone())
                })
                .collect();
            if !tell.is_empty() {
                ObserveSupport::notify(tell, observe);
            }
        }
        // The registered ids first: the hook store is never locked under
        // the functions lock (a registration takes them the other way).
        let registered: HashSet<String> = self.functions().keys().cloned().collect();
        let unregistered = self
            .inner
            .hooks
            .take_unregistered(|id| registered.contains(id));
        for id in unregistered {
            tracing::warn!(
                function_id = %id,
                "observer hooks are set for {id}, which this worker has not registered"
            );
        }
        // Reports buffered while disconnected wait for their functions'
        // confirmation; stats and anything else due go out now.
        self.inner.reporter.wake.notify_one();
    }

    /// The hello's replay: each function not sent on this connection yet
    /// goes in [`IIIInner::hello_frames`], for the connection loop to write
    /// before anything queued. One that needs `observe.v2` stays
    /// unregistered on an engine without it.
    fn register_negotiated_functions(&self, v2: bool) {
        let epoch = self.connection_epoch();
        let pending: Vec<_> = self
            .functions()
            .values()
            .map(|data| (data.observe.clone(), data.message.to_message()))
            .collect();
        if v2 {
            self.inner.warned_unsupported.lock_or_recover().clear();
        }
        let mut unsupported = Vec::new();
        let mut frames = Vec::new();
        for (entry, message) in pending {
            if entry.needs_v2() && !v2 {
                if entry.sent_on(epoch) {
                    self.withdraw_registration(&entry);
                } else if !entry.is_revoked() {
                    // Release what it kept from the previous connection.
                    self.release_function(&entry);
                }
                unsupported.push(entry.id.clone());
            } else {
                match Self::prepare_envelope(&message) {
                    Ok(envelope) => frames.extend(self.registration_envelope(&entry, envelope)),
                    Err(error) => tracing::warn!(error = %error, "registration rejected locally"),
                }
            }
        }
        self.inner.hello_frames.lock_or_recover().extend(frames);
        self.warn_unsupported(unsupported);
    }

    /// Unregisters a function sent on this connection to an engine that
    /// lacks `observe.v2`, which the function needs: it stays unregistered,
    /// with local dispatch off and its observers removed here.
    fn withdraw_registration(&self, entry: &Arc<FunctionEntry>) {
        self.inner
            .registration_replies
            .lock_or_recover()
            .retire(entry);
        entry.unmark_sent();
        entry.set_policy_reply(None);
        self.inner.registration_changed.notify_waiters();
        self.send_unregistration(&entry.id, self.connection_epoch());
        self.release_function(entry);
    }

    /// Queues the `unregisterfunction` of `id` for connection `epoch`. It is
    /// not written on a later one: that engine has nothing of it.
    fn send_unregistration(&self, id: &str, epoch: u64) {
        let message = Message::UnregisterFunction { id: id.to_owned() };
        match Self::prepare_envelope(&message) {
            Ok(mut envelope) => {
                envelope.restricted = Some((epoch, None));
                let _ = self.send_prepared(envelope);
            }
            Err(error) => tracing::warn!(error = %error, "unregistration rejected locally"),
        }
    }

    /// Warns, once per function, that the engine lacks `observe.v2`, which
    /// these functions need: they stay unregistered.
    fn warn_unsupported(&self, functions: Vec<String>) {
        let fresh: Vec<String> = {
            let mut warned = self.inner.warned_unsupported.lock_or_recover();
            functions
                .into_iter()
                .filter(|id| warned.insert(id.clone()))
                .collect()
        };
        for function_id in fresh {
            tracing::warn!(
                function_id = %function_id,
                code = observe_codes::UNSUPPORTED,
                "{}: {function_id} needs `observe.v2` (args_format, private, observable: false, \
                 on_observation_match or on_observation_deliver), which the engine does not advertise; it \
                 stays unregistered until the worker connects to an engine with it",
                observe_codes::UNSUPPORTED
            );
        }
    }

    fn fail_unsupported(entry: &ObserverEntry) {
        entry.set(
            ObserverState::Error,
            Some(ObserverReason {
                code: observe_codes::UNSUPPORTED.to_string(),
                message: "the engine does not support observe (no `observe.v1`)".to_string(),
            }),
            None,
        );
    }

    /// Sends `entry`'s `observe` on connection `epoch`, once: nothing when
    /// that connection is gone (the next one replays it), the handle is
    /// disposing or the engine refused it. It is listed before it goes out,
    /// so its answer finds it.
    /// The `observe` envelope for this connection's engine. One without
    /// `observe.capture` (0.25, or an rc engine with `observe.v2` only)
    /// decides the outcomes that fire from `source.on` alone, so it gets the
    /// `on` that `capture` implies; the first such envelope logs that this is
    /// deprecated. An engine with `observe.capture` never gets `on`.
    ///
    /// That frame too large to send is the size error: never the frame
    /// without `on`, which would observe other outcomes.
    fn prepare_observe(&self, message: &Message) -> Result<PreparedEnvelope, Error> {
        let on = match message {
            Message::Observe { source, .. } if !self.engine_observes_capture() => {
                crate::protocol::legacy_on(source.capture.as_deref())
            }
            _ => None,
        };
        let Some(on) = on else {
            return self.prepare_outbound(message);
        };
        self.warn_legacy_on();
        let mut frame = serde_json::to_value(message)?;
        frame["source"]["on"] = Value::from(on);
        let payload = serde_json::to_string(&frame)?;
        let size = payload.len();
        if size > MAX_JSON_MESSAGE_BYTES {
            return Err(Error::Remote {
                code: "payload_too_large".to_string(),
                message: format!(
                    "Serialized JSON envelope is {size} bytes; limit is {MAX_JSON_MESSAGE_BYTES} bytes. Use streams for larger payloads: https://iii.dev/docs/creating-workers/streaming#payload-size"
                ),
                stacktrace: None,
                details: None,
            });
        }
        Ok(
            PreparedEnvelope::from_json(payload, Self::registration_key(message), None)
                .observe_family(),
        )
    }

    fn send_observe(&self, entry: &Arc<ObserverEntry>, epoch: u64) {
        let _order = entry.send_lock.lock_or_recover();
        if entry.disposing.load(Ordering::Acquire)
            || entry.is_refused()
            || self.connection_epoch() != epoch
            || entry.sent_epoch.load(Ordering::Acquire) == epoch
        {
            return;
        }
        let mut envelope = match self.prepare_observe(&entry.message) {
            Ok(envelope) => envelope,
            Err(error) => {
                tracing::warn!(observer_id = %entry.id, error = %error, "observe not sent");
                // a frame too large to send is this observer's error
                if let Some(body) = error.invocation_error() {
                    entry.set(
                        ObserverState::Error,
                        Some(ObserverReason {
                            code: body.code.clone(),
                            message: body.message.clone(),
                        }),
                        None,
                    );
                }
                return;
            }
        };
        envelope.order = entry.seq;
        entry.sent_epoch.store(epoch, Ordering::Release);
        entry.sent.store(true, Ordering::Release);
        self.inner
            .observers
            .lock_or_recover()
            .routes
            .entry(entry.id.clone())
            .or_default()
            .push_back(ObserverRoute {
                entry: entry.clone(),
                epoch,
                answered: false,
            });
        if let Err(error) = self.send_prepared(envelope) {
            tracing::warn!(observer_id = %entry.id, error = %error, "observe not sent");
        }
    }

    /// Starts tracking a new observer: sent at once when this connection's
    /// engine takes observes, failed when it does not support observe, and
    /// sent with the replay on `WorkerRegistered` before that.
    /// Returns false, sending nothing, when a handle holds the id.
    pub(crate) fn track_observer(&self, entry: Arc<ObserverEntry>) -> bool {
        let open = {
            let mut book = self.inner.observers.lock_or_recover();
            match book.held.entry(entry.id.clone()) {
                std::collections::hash_map::Entry::Occupied(_) => return false,
                std::collections::hash_map::Entry::Vacant(slot) => slot.insert(entry.clone()),
            };
            book.open_epoch
        };
        match open {
            Some(epoch) => self.send_observe(&entry, epoch),
            None if self.inner.engine_features.load(Ordering::SeqCst) == ENGINE_WITHOUT_OBSERVE => {
                Self::fail_unsupported(&entry)
            }
            None => {}
        }
        true
    }

    /// Frees the id `entry` holds, unless another handle holds it: the
    /// observer is not replayed again.
    pub(crate) fn forget_observer(&self, entry: &ObserverEntry) {
        let mut book = self.inner.observers.lock_or_recover();
        if book
            .held
            .get(&entry.id)
            .is_some_and(|held| std::ptr::eq(Arc::as_ptr(held), entry))
        {
            book.held.remove(&entry.id);
        }
    }

    /// The handle the `observeresult` in `state` for observer `id` on this
    /// connection answers, and whether it refuses its `observe` (see
    /// [`ObserverBook::observe_result`]).
    fn answered_observe(
        &self,
        id: &str,
        state: &ObserverState,
    ) -> Option<(Arc<ObserverEntry>, bool)> {
        let epoch = self.connection_epoch();
        self.inner
            .observers
            .lock_or_recover()
            .observe_result(id, epoch, state)
    }

    /// The handle the `observerstatechanged` in `state` for observer `id`
    /// on this connection is for (see [`ObserverBook::state_changed`]).
    fn answered_state_change(&self, id: &str, state: &ObserverState) -> Option<Arc<ObserverEntry>> {
        let epoch = self.connection_epoch();
        self.inner
            .observers
            .lock_or_recover()
            .state_changed(id, epoch, state)
    }

    fn apply_observer_state(
        &self,
        entry: &Arc<ObserverEntry>,
        state: ObserverState,
        reason: Option<ErrorBody>,
        fires: Option<u64>,
    ) {
        if state == ObserverState::Disposed {
            if self.observe_again(entry, reason.as_ref()) {
                return;
            }
            // Disposed by the engine (policy, expiry, grace): not replayed.
            self.forget_observer(entry);
        }
        entry.set(state, reason.map(ObserverReason::from), fires);
    }

    /// The engine disposed `entry`'s observer while this worker was away
    /// past the grace period (`OBSERVER_DISCONNECTED`, normally its answer to
    /// the replay), and the connection that hears it may observe the id
    /// again at once, as a new observer (acceptance E17). A handle without
    /// `max_fires` or `expires_in`, neither disposing, refused nor in
    /// `error`, does so once per connection: it keeps its id, goes `pending` with its fires
    /// back at 0, and its `observe` goes out like a first one. Returns
    /// false, changing nothing, for any other handle.
    fn observe_again(&self, entry: &Arc<ObserverEntry>, reason: Option<&ErrorBody>) -> bool {
        if reason.is_none_or(|reason| reason.code != observe_codes::OBSERVER_DISCONNECTED)
            // a new observer would restart its counters (decision 56)
            || !matches!(
                entry.message,
                Message::Observe {
                    max_fires: None,
                    expires_in_ms: None,
                    ..
                }
            )
        {
            return false;
        }
        let epoch = self.connection_epoch();
        {
            let _order = entry.send_lock.lock_or_recover();
            if entry.disposing.load(Ordering::Acquire)
                || entry.is_refused()
                || entry.state() == ObserverState::Error
                || entry.observed_again_epoch.swap(epoch, Ordering::AcqRel) == epoch
            {
                return false;
            }
            // its `observe` goes out on this connection again
            entry.sent_epoch.store(NOT_SENT, Ordering::Release);
        }
        tracing::info!(
            observer_id = %entry.id,
            "the engine disposed observer {} while this worker was away past the grace period; observing it again",
            entry.id
        );
        entry.set(ObserverState::Pending, None, Some(0));
        // otherwise the next connection's replay sends it
        if self.inner.observers.lock_or_recover().open_epoch == Some(epoch) {
            self.send_observe(entry, epoch);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::ffi::OsString;

    use serde_json::json;

    use crate::protocol::CallRequest;

    use futures_util::SinkExt;
    use iii_helpers::http::{HttpInvocationConfig, HttpMethod};

    use super::*;
    use crate::{InitOptions, register_worker};

    use std::sync::atomic::AtomicUsize;

    static ENV_MUTEX: Mutex<()> = Mutex::new(());

    struct ScopedEnvVar {
        key: &'static str,
        previous: Option<OsString>,
        _lock: MutexGuard<'static, ()>,
    }

    impl ScopedEnvVar {
        fn new(key: &'static str) -> Self {
            let lock = ENV_MUTEX.lock_or_recover();
            let previous = std::env::var_os(key);
            Self {
                key,
                previous,
                _lock: lock,
            }
        }

        fn set(&self, value: &str) {
            // SAFETY: this guard holds the shared test mutex until the
            // original environment value is restored.
            unsafe {
                std::env::set_var(self.key, value);
            }
        }

        fn remove(&self) {
            // SAFETY: this guard holds the shared test mutex until the
            // original environment value is restored.
            unsafe {
                std::env::remove_var(self.key);
            }
        }
    }

    impl Drop for ScopedEnvVar {
        fn drop(&mut self) {
            // SAFETY: restoration happens while this guard still holds the
            // shared test mutex, including when a test unwinds after a panic.
            unsafe {
                match self.previous.take() {
                    Some(value) => std::env::set_var(self.key, value),
                    None => std::env::remove_var(self.key),
                }
            }
        }
    }

    /// Raw TCP listener that accepts and then holds sockets open without
    /// ever answering (or even reading) the WS handshake — the stalled /
    /// half-open link from MOT-3857.
    async fn spawn_stalled_listener() -> (std::net::SocketAddr, Arc<AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepted = Arc::new(AtomicUsize::new(0));
        let counter = accepted.clone();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((sock, _)) = listener.accept().await {
                counter.fetch_add(1, Ordering::SeqCst);
                held.push(sock);
            }
        });
        (addr, accepted)
    }

    /// WS server that completes handshakes and counts them. A `silent`
    /// server then holds the socket without polling it (no auto-pong, no
    /// frames — half-open link); a polling server reads frames, which lets
    /// tungstenite's auto-pong answer client pings.
    async fn spawn_ws_server(silent: bool) -> (std::net::SocketAddr, Arc<AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        (addr, serve_ws(listener, silent))
    }

    fn serve_ws(listener: tokio::net::TcpListener, silent: bool) -> Arc<AtomicUsize> {
        let handshakes = Arc::new(AtomicUsize::new(0));
        let counter = handshakes.clone();
        tokio::spawn(async move {
            while let Ok((sock, _)) = listener.accept().await {
                let counter = counter.clone();
                tokio::spawn(async move {
                    let Ok(mut ws) = tokio_tungstenite::accept_async(sock).await else {
                        return;
                    };
                    counter.fetch_add(1, Ordering::SeqCst);
                    if silent {
                        std::future::pending::<()>().await;
                    }
                    while let Some(frame) = ws.next().await {
                        if frame.is_err() {
                            break;
                        }
                    }
                });
            }
        });
        handshakes
    }

    fn client_with_timings(addr: std::net::SocketAddr, timings: ConnTimings) -> IIIClient {
        let iii = IIIClient::new(&format!("ws://{addr}"));
        // Keep OTel out of these tests: its exporter would dial the same
        // server and pollute the connection counters.
        *iii.inner.otel_config.lock_or_recover() = Some(OtelConfig {
            enabled: Some(false),
            ..Default::default()
        });
        *iii.inner.timings.lock_or_recover() = timings;
        iii.connect();
        iii
    }

    async fn wait_for_count(counter: &AtomicUsize, want: usize, within: Duration) -> usize {
        let deadline = Instant::now() + within;
        loop {
            let n = counter.load(Ordering::SeqCst);
            if n >= want || Instant::now() >= deadline {
                return n;
            }
            sleep(Duration::from_millis(25)).await;
        }
    }

    #[tokio::test]
    async fn the_first_connect_retries_soon_while_the_engine_is_still_starting() {
        // Nothing listens there yet, as when a worker starts beside its engine.
        let addr = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let iii = client_with_timings(addr, ConnTimings::default());
        sleep(Duration::from_millis(150)).await;
        let handshakes = serve_ws(tokio::net::TcpListener::bind(addr).await.unwrap(), false);

        let n = wait_for_count(&handshakes, 1, Duration::from_millis(1500)).await;
        iii.shutdown_async().await;
        assert_eq!(n, 1, "the first connect waited the whole retry delay");
    }

    #[tokio::test]
    async fn connect_timeout_abandons_stalled_connect_and_retries() {
        let (addr, accepted) = spawn_stalled_listener().await;
        let iii = client_with_timings(
            addr,
            ConnTimings {
                connect_timeout: Duration::from_millis(150),
                retry_delay: Duration::from_millis(100),
                ..ConnTimings::default()
            },
        );

        // Without the connect timeout the first attempt wedges forever and
        // no second TCP connect ever happens.
        let n = wait_for_count(&accepted, 2, Duration::from_secs(5)).await;
        iii.shutdown_async().await;
        assert!(
            n >= 2,
            "stalled connect must be abandoned and retried, saw {n} attempts"
        );
    }

    #[tokio::test]
    async fn idle_timeout_reconnects_when_engine_goes_silent() {
        let (addr, handshakes) = spawn_ws_server(true).await;
        let iii = client_with_timings(
            addr,
            ConnTimings {
                connect_timeout: Duration::from_secs(5),
                // Ping never fires: idle detection must not depend on the
                // ping cadence (and a polled test server would auto-pong).
                ping_interval: Duration::from_secs(30),
                idle_timeout: Duration::from_millis(250),
                retry_delay: Duration::from_millis(100),
                ..ConnTimings::default()
            },
        );

        // A half-open link produces no frames; the idle deadline must tear
        // the connection down and reconnect (replaying registrations).
        let n = wait_for_count(&handshakes, 2, Duration::from_secs(5)).await;
        iii.shutdown_async().await;
        assert!(
            n >= 2,
            "silent link must force a reconnect, saw {n} handshakes"
        );
    }

    #[tokio::test]
    async fn keepalive_pings_hold_healthy_connection_open() {
        let (addr, handshakes) = spawn_ws_server(false).await;
        let iii = client_with_timings(
            addr,
            ConnTimings {
                connect_timeout: Duration::from_secs(5),
                ping_interval: Duration::from_millis(100),
                idle_timeout: Duration::from_secs(1),
                retry_delay: Duration::from_millis(100),
                ..ConnTimings::default()
            },
        );

        // Pongs elicited by our pings count as liveness: well past the idle
        // window, the original connection must still be the only one.
        sleep(Duration::from_millis(1500)).await;
        let n = handshakes.load(Ordering::SeqCst);
        iii.shutdown_async().await;
        assert_eq!(n, 1, "healthy pinged connection must not be torn down");
    }

    /// An engine that says no hello: the calls wait `hello_wait`, not for
    /// ever, and keep their order. The registrations still wait for it.
    #[tokio::test]
    async fn without_a_hello_the_calls_go_out_after_a_while() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hello_wait = Duration::from_millis(400);
        let iii = client_with_timings(
            listener.local_addr().unwrap(),
            ConnTimings {
                hello_wait,
                ..ConnTimings::default()
            },
        );
        iii.register_function("me::cb", RegisterFunction::new(Ok::<Value, Error>));
        let (socket, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
        let connected = Instant::now();
        let mut called = Vec::new();
        for function_id in ["elsewhere::a", "me::cb", "elsewhere::b"] {
            let mut request = CallRequest::new(function_id, Value::Null);
            request.action = Some(CallAction::Void);
            iii.call(request).await.unwrap();
        }
        while called.len() < 4 {
            let frame = tokio::time::timeout(Duration::from_secs(5), ws.next())
                .await
                .unwrap_or_else(|_| panic!("the calls still wait: {called:?}"))
                .unwrap()
                .unwrap();
            if let WsMessage::Text(text) = frame {
                let frame: Value = serde_json::from_str(text.as_str()).unwrap();
                called.push(
                    frame["function_id"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string(),
                );
                if called.len() == 2 {
                    assert!(
                        connected.elapsed() >= hello_wait / 2,
                        "the call did not wait"
                    );
                }
            }
        }
        assert_eq!(
            called,
            [
                "engine::workers::register",
                "elsewhere::a",
                "me::cb",
                "elsewhere::b"
            ]
        );
        let hello = r#"{"type":"workerregistered","worker_id":"w","features":[]}"#;
        ws.send(WsMessage::Text(hello.into())).await.unwrap();
        let frame = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("no registration after the hello")
            .unwrap()
            .unwrap();
        assert!(
            frame.to_text().unwrap().contains("registerfunction"),
            "{frame}"
        );
        iii.shutdown_async().await;
    }

    /// WS server that reports how each connection ended: `true` for a close
    /// frame, `false` for a socket that went away without one.
    async fn spawn_close_recorder() -> (std::net::SocketAddr, mpsc::UnboundedReceiver<bool>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok((sock, _)) = listener.accept().await {
                let tx = tx.clone();
                tokio::spawn(async move {
                    let Ok(mut ws) = tokio_tungstenite::accept_async(sock).await else {
                        return;
                    };
                    let closed = loop {
                        match ws.next().await {
                            Some(Ok(WsMessage::Close(_))) => break true,
                            Some(Ok(_)) => {}
                            Some(Err(_)) | None => break false,
                        }
                    };
                    let _ = tx.send(closed);
                });
            }
        });
        (addr, rx)
    }

    #[tokio::test]
    async fn shutdown_closes_the_connection_with_a_close_frame() {
        let (addr, mut ends) = spawn_close_recorder().await;
        let iii = client_with_timings(addr, ConnTimings::default());
        let deadline = Instant::now() + Duration::from_secs(5);
        while iii.get_connection_state() != IIIConnectionState::Connected {
            assert!(Instant::now() < deadline, "never connected");
            sleep(Duration::from_millis(10)).await;
        }

        iii.shutdown_async().await;

        // Without one the engine logs a reset ("Connection reset without
        // closing handshake") for every worker that stops.
        let closed = tokio::time::timeout(Duration::from_secs(5), ends.recv())
            .await
            .expect("the connection never ended")
            .unwrap();
        assert!(closed, "a stopping worker must send a close frame");
    }

    #[tokio::test]
    async fn shutdown_async_removes_the_worker_marker() {
        // Nothing listens there: the marker must not wait for a connection.
        let iii = client_with_timings("127.0.0.1:1".parse().unwrap(), ConnTimings::default());
        let path = iii
            .inner
            .marker
            .lock_or_recover()
            .as_ref()
            .unwrap()
            .0
            .clone();
        let path = path.expect("HOME must be writable for this test");
        assert!(path.exists());

        // `iii call` exits right after this, without joining the thread.
        iii.shutdown_async().await;
        assert!(!path.exists(), "{} outlived shutdown_async", path.display());
    }

    #[tokio::test]
    async fn a_fatal_rejection_removes_the_worker_marker() {
        let iii = client_with_timings(
            "127.0.0.1:1".parse().unwrap(),
            ConnTimings {
                retry_delay: Duration::from_millis(10),
                ..ConnTimings::default()
            },
        );
        let path = iii
            .inner
            .marker
            .lock_or_recover()
            .as_ref()
            .unwrap()
            .0
            .clone()
            .expect("HOME must be writable for this test");
        assert!(path.exists());

        let payload = json!({
            "type": "registrationrejected",
            "code": "WORKER_NAMESPACE_CONFLICT",
            "namespace": "orders",
            "worker_name": "checkout",
            "owner_worker_id": "worker-abc",
        })
        .to_string();
        iii.handle_message(&payload).unwrap();

        // No shutdown: the application keeps the client after the rejection.
        let thread = iii
            .inner
            .connection_thread
            .lock_or_recover()
            .take()
            .unwrap();
        tokio::task::spawn_blocking(move || thread.join())
            .await
            .unwrap()
            .unwrap();
        assert!(!path.exists(), "{} outlived the rejection", path.display());
    }

    type Handshake = (String, tokio_tungstenite::tungstenite::http::HeaderMap);

    /// WS server that reports each handshake's request URI and headers.
    // tungstenite's handshake callback is forced to return its large error type.
    #[allow(clippy::result_large_err)]
    async fn spawn_handshake_recorder() -> (std::net::SocketAddr, mpsc::UnboundedReceiver<Handshake>)
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok((sock, _)) = listener.accept().await {
                let tx = tx.clone();
                tokio::spawn(async move {
                    let record =
                        |req: &tokio_tungstenite::tungstenite::handshake::server::Request, resp| {
                            let _ = tx.send((req.uri().to_string(), req.headers().clone()));
                            Ok(resp)
                        };
                    let Ok(mut ws) = tokio_tungstenite::accept_hdr_async(sock, record).await else {
                        return;
                    };
                    while let Some(Ok(_)) = ws.next().await {}
                });
            }
        });
        (addr, rx)
    }

    async fn next_handshake(rx: &mut mpsc::UnboundedReceiver<Handshake>) -> Handshake {
        tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("no handshake within 5s")
            .expect("recorder stopped")
    }

    #[tokio::test]
    async fn worker_upgrade_uses_the_configured_namespace_not_a_custom_header() {
        use crate::protocol::WORKER_NAMESPACE_HEADER;
        let (addr, mut recorded) = spawn_handshake_recorder().await;
        let client = IIIClient::new(&format!("ws://{addr}"));
        client.set_headers(HashMap::from([(
            WORKER_NAMESPACE_HEADER.to_uppercase(),
            "wrong".into(),
        )]));
        for (namespace, encoded) in [(Some("café"), Some("Y2Fmw6k")), (None, None)] {
            let (_socket, _) = client.connect_socket(namespace).await.unwrap();
            let (_, headers) = next_handshake(&mut recorded).await;
            assert_eq!(
                headers
                    .get(WORKER_NAMESPACE_HEADER)
                    .map(|h| h.to_str().unwrap()),
                encoded
            );
        }
    }

    fn connect_recording(
        addr: std::net::SocketAddr,
        headers: Option<HashMap<String, String>>,
    ) -> IIIClient {
        let iii = IIIClient::new(&format!("ws://{addr}"));
        // Keep OTel's exporter from dialing the recorder too.
        *iii.inner.otel_config.lock_or_recover() = Some(OtelConfig {
            enabled: Some(false),
            ..Default::default()
        });
        if let Some(headers) = headers {
            iii.set_headers(headers);
        }
        iii.connect();
        iii
    }

    fn channel_ref(direction: &str) -> Value {
        serde_json::json!({ "channel_id": "chan", "access_key": "key", "direction": direction })
    }

    /// `III_TOKEN` alone authenticates the main connection and both channel
    /// ends, and an explicit `Authorization` wins on each of them. Sync because
    /// the env guard is a std mutex that must not be held across an await.
    #[test]
    fn iii_token_authenticates_the_handshake_of_the_connection_and_channels() {
        use crate::{InputStream, OutputStream};

        let env = ScopedEnvVar::new("III_TOKEN");
        env.set("secret");
        let explicit =
            HashMap::from([("authorization".to_string(), "Bearer explicit".to_string())]);

        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let (addr, mut rx) = spawn_handshake_recorder().await;
            let auth = |h: &Handshake| {
                h.1.get("authorization")
                    .map(|v| v.to_str().unwrap().to_string())
            };

            let iii = connect_recording(addr, None);
            assert_eq!(
                auth(&next_handshake(&mut rx).await).as_deref(),
                Some("Bearer secret")
            );
            iii.shutdown_async().await;

            let iii = connect_recording(addr, Some(explicit.clone()));
            assert_eq!(
                auth(&next_handshake(&mut rx).await).as_deref(),
                Some("Bearer explicit")
            );
            iii.shutdown_async().await;

            // A stream bound to a client dials its engine with its headers. The
            // base query survives, and the channel's own params follow it.
            let base = IIIClient::new(&format!("ws://{addr}/?token=abc"));
            let writer: OutputStream = serde_json::from_value(channel_ref("write")).unwrap();
            writer.bind(&base).send_text("hi").await.unwrap();
            let handshake = next_handshake(&mut rx).await;
            assert_eq!(handshake.0, "/ws/channels/chan?token=abc&key=key&dir=write");
            assert_eq!(auth(&handshake).as_deref(), Some("Bearer secret"));

            let reader: InputStream = serde_json::from_value(channel_ref("read")).unwrap();
            reader.bind(&base);
            let _ = tokio::time::timeout(Duration::from_millis(500), reader.read_all()).await;
            let handshake = next_handshake(&mut rx).await;
            assert_eq!(handshake.0, "/ws/channels/chan?token=abc&key=key&dir=read");
            assert_eq!(auth(&handshake).as_deref(), Some("Bearer secret"));

            let explicit_client = IIIClient::new(&format!("ws://{addr}/?token=abc"));
            explicit_client.set_headers(explicit);
            let writer: OutputStream = serde_json::from_value(channel_ref("write")).unwrap();
            writer.bind(&explicit_client).send_text("hi").await.unwrap();
            assert_eq!(
                auth(&next_handshake(&mut rx).await).as_deref(),
                Some("Bearer explicit")
            );
        });
    }

    /// Telemetry dials the engine too, so it gets the connection's handshake
    /// headers unless the caller set its own.
    #[test]
    fn telemetry_config_gets_the_handshake_headers() {
        let env = ScopedEnvVar::new("III_TOKEN");
        env.set("secret");
        let iii = IIIClient::new("ws://engine.test");
        iii.set_headers(HashMap::from([("x-other".into(), "kept".into())]));

        let headers = iii.take_otel_config().engine_ws_headers.unwrap();
        assert_eq!(headers["x-other"], "kept");
        assert_eq!(headers["Authorization"], "Bearer secret");

        let own = HashMap::from([("x-own".to_string(), "1".to_string())]);
        iii.set_otel_config(OtelConfig {
            engine_ws_headers: Some(own.clone()),
            ..Default::default()
        });
        assert_eq!(iii.take_otel_config().engine_ws_headers, Some(own));
    }

    #[test]
    fn handshake_headers_add_a_bearer_only_for_a_non_blank_token() {
        let env = ScopedEnvVar::new("III_TOKEN");
        let kept = HashMap::from([("x-other".to_string(), "kept".to_string())]);

        env.remove();
        assert_eq!(handshake_headers(None), HashMap::new());
        for blank in ["", "  \t "] {
            env.set(blank);
            assert_eq!(handshake_headers(Some(kept.clone())), kept);
        }

        env.set(" secret\n");
        let mut with_bearer = kept.clone();
        with_bearer.insert("Authorization".to_string(), "Bearer secret".to_string());
        assert_eq!(handshake_headers(Some(kept)), with_bearer);

        let explicit =
            HashMap::from([("AUTHORIZATION".to_string(), "Bearer explicit".to_string())]);
        assert_eq!(handshake_headers(Some(explicit.clone())), explicit);
    }

    #[test]
    fn remote_function_handler_alias_remains_single_arg() {
        // Compile-time back-compat guard: the public RemoteFunctionHandler alias keeps
        // its pre-metadata single-argument shape; the sidecar-aware form is the separate
        // RemoteFunctionHandlerWithMetadata alias.
        let legacy: crate::types::RemoteFunctionHandler =
            std::sync::Arc::new(|input| Box::pin(async move { Ok(input) }));
        let with_meta: crate::types::RemoteFunctionHandlerWithMetadata =
            std::sync::Arc::new(|input, _metadata| Box::pin(async move { Ok(input) }));
        drop((legacy, with_meta));
    }

    #[tokio::test]
    #[allow(deprecated)] // RegisterFunction::http is deprecated (iii-http-functions).
    async fn register_function_with_http_config_stores_and_unregister_removes() {
        let iii = register_worker("ws://localhost:1234", InitOptions::default());
        let config = HttpInvocationConfig {
            url: "https://example.com/invoke".to_string(),
            method: HttpMethod::Post,
            timeout_ms: Some(30000),
            headers: HashMap::new(),
            auth: None,
        };

        let func_ref = iii.register_function("external::my_lambda", RegisterFunction::http(config));

        assert_eq!(func_ref.id, "external::my_lambda");
        assert_eq!(iii.inner.functions.lock().unwrap().len(), 1);

        func_ref.unregister();

        assert_eq!(iii.inner.functions.lock().unwrap().len(), 0);
    }

    #[tokio::test]
    #[should_panic(expected = "id is required")]
    #[allow(deprecated)] // RegisterFunction::http is deprecated (iii-http-functions).
    async fn register_function_rejects_empty_id() {
        let iii = register_worker("ws://localhost:1234", InitOptions::default());
        let config = HttpInvocationConfig {
            url: "https://example.com/invoke".to_string(),
            method: HttpMethod::Post,
            timeout_ms: None,
            headers: HashMap::new(),
            auth: None,
        };

        iii.register_function("", RegisterFunction::http(config));
    }

    #[tokio::test]
    async fn register_function_takes_id_then_builder() {
        let iii = register_worker("ws://localhost:1234", InitOptions::default());
        let func_ref = iii.register_function(
            "test::reshaped::ordering",
            RegisterFunction::new_async(|input: Value| async move { Ok(input) })
                .description("reshaped")
                .metadata(json!({"owner": "sdk"})),
        );
        assert_eq!(func_ref.id, "test::reshaped::ordering");

        let funcs = iii.inner.functions.lock().unwrap();
        let stored = funcs.get("test::reshaped::ordering").expect("stored");
        assert_eq!(stored.message.id, "test::reshaped::ordering");
        assert_eq!(stored.message.description.as_deref(), Some("reshaped"));
        assert_eq!(stored.message.metadata, Some(json!({"owner": "sdk"})));
        assert!(stored.handler.is_some());
    }

    /// iii fx: each registration takes its function's entry of
    /// `interface.json`, and keeps it in the message that a reconnect sends.
    #[tokio::test]
    async fn a_registration_takes_its_entry_of_interface_json() {
        let dir = std::env::temp_dir().join(format!("iii-fx-client-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("interface.json");
        std::fs::write(
            &file,
            r#"{"functions": [{"id": "notes::save", "grade": "confirmed", "laws": ["idempotent"],
                "effects": [{"kind": "write", "name": "notes:Notes"}]}]}"#,
        )
        .unwrap();
        let (interface, warning) =
            crate::interface::Interface::load(&crate::interface::Located::Named(file));
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(warning.is_none());

        let iii = IIIClient::with_interface(
            "ws://127.0.0.1:0",
            WorkerMetadata::default(),
            WorkerIdentityMode::Explicit,
            interface,
            None,
        );
        let handler = || RegisterFunction::new_async(|input: Value| async move { Ok(input) });
        iii.register_function("notes::save", handler());
        iii.register_function("notes::other", handler());

        let funcs = iii.inner.functions.lock().unwrap();
        assert_eq!(
            funcs["notes::save"].message.effects,
            Some(json!({
                "list": [{ "kind": "write", "name": "notes:Notes" }],
                "grade": "confirmed",
                "laws": ["idempotent"]
            }))
        );
        assert_eq!(funcs["notes::other"].message.effects, None);
        drop(funcs);
        // The hello of each connection sends the messages kept in memory:
        // the same list.
        hello(&iii, false);
        let replay: Vec<Value> = iii
            .inner
            .hello_frames
            .lock_or_recover()
            .iter()
            .map(|envelope| serde_json::from_str(envelope.payload.as_str()).unwrap())
            .collect();
        let saved = replay.iter().find(|m| m["id"] == "notes::save").unwrap();
        assert_eq!(saved["effects"]["list"][0]["name"], "notes:Notes");
        let other = replay.iter().find(|m| m["id"] == "notes::other").unwrap();
        assert!(other.get("effects").is_none());
    }

    /// iii fx: the schemas of a registration come from its options, then its
    /// handler's types, then its entry of `interface.json`. `null` is none.
    #[tokio::test]
    async fn a_registration_takes_the_schemas_of_interface_json_last() {
        let dir = std::env::temp_dir().join(format!("iii-fx-schemas-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("interface.json");
        let entry = |id: &str, request: Value| {
            json!({ "id": id, "grade": "unknown", "laws": null, "effects": null,
                    "request": request, "response": { "title": "FileResponse" } })
        };
        let request = json!({ "title": "FileRequest" });
        let functions = json!({ "functions": [
            entry("s::bare", request.clone()),
            entry("s::typed", request.clone()),
            entry("s::options", request.clone()),
            entry("s::null", Value::Null),
        ] });
        std::fs::write(&file, functions.to_string()).unwrap();
        let (interface, warning) =
            crate::interface::Interface::load(&crate::interface::Located::Named(file));
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(warning.is_none());
        let iii = IIIClient::with_interface(
            "ws://127.0.0.1:0",
            WorkerMetadata::default(),
            WorkerIdentityMode::Explicit,
            interface,
            None,
        );

        #[derive(serde::Deserialize, schemars::JsonSchema)]
        struct In {}
        #[derive(serde::Serialize, schemars::JsonSchema)]
        struct Out {}
        async fn typed(_: In) -> Result<Out, Error> {
            Ok(Out {})
        }
        // A registration with no handler derives no schema.
        let bare = |id: &str| RegisterFunctionMessage::with_id(id.to_string());
        iii.register_function_inner(bare("s::bare"), None);
        iii.register_function("s::typed", RegisterFunction::new_async(typed));
        let mut options = bare("s::options");
        options.request_format = Some(json!({ "title": "Options" }));
        options.response_format = Some(Value::Null);
        iii.register_function_inner(options, None);
        iii.register_function_inner(bare("s::null"), None);
        iii.register_function_inner(bare("s::absent"), None);

        let funcs = iii.inner.functions.lock().unwrap();
        let schemas = |id: &str| {
            let message = &funcs[id].message;
            let title = |schema: &Option<Value>| schema.as_ref().map(|s| s["title"].clone());
            (
                title(&message.request_format),
                title(&message.response_format),
            )
        };
        let file_response = Some(json!("FileResponse"));
        assert_eq!(
            schemas("s::bare"),
            (Some(json!("FileRequest")), file_response.clone())
        );
        assert_eq!(schemas("s::typed"), (Some(json!("In")), Some(json!("Out"))));
        assert_eq!(
            schemas("s::options"),
            (Some(json!("Options")), file_response.clone())
        );
        assert_eq!(schemas("s::null"), (None, file_response));
        assert_eq!(schemas("s::absent"), (None, None));
    }

    #[tokio::test]
    async fn register_function_metadata_builder_is_optional() {
        let clean = RegisterFunction::new_async(|input: Value| async move { Ok(input) });
        assert!(
            clean.message.metadata.is_none(),
            "metadata should be absent unless the builder method is used"
        );

        let metadata = json!({"owner": "billing-team", "priority": "high"});
        let with_metadata = RegisterFunction::new_async(|input: Value| async move { Ok(input) })
            .metadata(metadata.clone());
        assert_eq!(with_metadata.message.metadata, Some(metadata));
    }

    #[tokio::test]
    #[allow(deprecated)] // RegisterFunction::http is deprecated (iii-http-functions).
    async fn register_function_http_variant_has_no_handler() {
        let iii = register_worker("ws://localhost:1234", InitOptions::default());
        let config = HttpInvocationConfig {
            url: "https://example.com/invoke".to_string(),
            method: HttpMethod::Post,
            timeout_ms: Some(30_000),
            headers: HashMap::new(),
            auth: None,
        };

        let func_ref = iii.register_function("external::reshaped", RegisterFunction::http(config));

        assert_eq!(func_ref.id, "external::reshaped");
        let funcs = iii.inner.functions.lock().unwrap();
        let stored = funcs.get("external::reshaped").expect("stored");
        assert!(
            stored.handler.is_none(),
            "handler should be None for HTTP invocation"
        );
        assert!(
            stored.message.invocation.is_some(),
            "invocation should be set"
        );
    }

    #[tokio::test]
    async fn register_function_new_async_extracts_schemas() {
        #[derive(serde::Deserialize, schemars::JsonSchema)]
        struct In {
            name: String,
        }
        #[derive(serde::Serialize, schemars::JsonSchema)]
        struct Out {
            message: String,
        }
        async fn greet(input: In) -> Result<Out, Error> {
            Ok(Out {
                message: format!("Hello, {}!", input.name),
            })
        }

        let reg = RegisterFunction::new_async(greet).into_parts();
        assert!(reg.message.request_format.is_some());
        assert!(reg.message.response_format.is_some());
        assert_eq!(reg.message.request_format.as_ref().unwrap()["title"], "In");
        assert_eq!(
            reg.message.response_format.as_ref().unwrap()["title"],
            "Out"
        );
    }

    #[tokio::test]
    async fn register_function_request_format_setter_overrides_auto_extraction() {
        #[derive(serde::Deserialize, schemars::JsonSchema)]
        struct In {
            name: String,
        }
        async fn handler(input: In) -> Result<String, Error> {
            Ok(input.name)
        }

        let custom = json!({"custom": true});
        let reg = RegisterFunction::new_async(handler)
            .request_format(custom.clone())
            .into_parts();
        assert_eq!(reg.message.request_format.as_ref().unwrap(), &custom);
    }

    /// A `null` option sets no schema: the handler's types still give theirs.
    #[tokio::test]
    async fn a_null_schema_option_keeps_the_handler_schema() {
        #[derive(serde::Deserialize, schemars::JsonSchema)]
        struct In {}
        #[derive(serde::Serialize, schemars::JsonSchema)]
        struct Out {}
        async fn typed(_: In) -> Result<Out, Error> {
            Ok(Out {})
        }

        let reg = RegisterFunction::new_async(typed)
            .request_format(Value::Null)
            .response_format(Value::Null)
            .into_parts();
        assert_eq!(reg.message.request_format.unwrap()["title"], "In");
        assert_eq!(reg.message.response_format.unwrap()["title"], "Out");

        // A schema set, then `null`: the handler's again.
        let reg = RegisterFunction::new(|_: In| Ok(Out {}))
            .request_format(json!({ "title": "Options" }))
            .request_format(Value::Null)
            .into_parts();
        assert_eq!(reg.message.request_format.unwrap()["title"], "In");
    }

    #[tokio::test]
    async fn register_function_untyped_runs_handler() {
        let iii = register_worker("ws://localhost:1234", InitOptions::default());
        let _func_ref = iii.register_function(
            "test::untyped",
            RegisterFunction::new_async(|input: Value| async move { Ok(json!({ "echo": input })) }),
        );
        let handler = {
            let funcs = iii.inner.functions.lock().unwrap();
            let stored = funcs.get("test::untyped").expect("stored");
            stored.handler.as_ref().expect("has handler").clone()
        };
        let out = call_handler(&handler, json!({"name": "world"}), None).await;
        assert_eq!(out, json!({"echo": {"name": "world"}}));
    }

    /// What `handler` answers, which is the same for a tree and for text.
    async fn call_handler(
        handler: &PayloadHandler,
        input: Value,
        metadata: Option<Value>,
    ) -> Value {
        let text = Payload::Text(input.to_string());
        let from_text = handler(text, metadata.clone()).await.unwrap();
        assert!(matches!(from_text, Payload::Text(_)), "{from_text:?}");
        let from_tree = handler(Payload::Tree(input), metadata).await.unwrap();
        assert!(matches!(from_tree, Payload::Tree(_)), "{from_tree:?}");
        let output = from_tree.into_value().unwrap();
        assert_eq!(from_text.into_value().unwrap(), output);
        output
    }

    /// `into_handler` gives a handler that is called with a tree, and an
    /// implementation of its own can give one to register.
    #[tokio::test]
    async fn a_handler_made_with_into_handler_takes_a_tree() {
        let sync = IntoSyncHandler::into_handler(|n: i64| Ok(n + 1));
        assert_eq!(sync(json!(1), None).await.unwrap(), json!(2));
        assert!(matches!(
            sync(json!("a"), None).await.unwrap_err(),
            Error::Serde(_)
        ));
        let with_metadata =
            IntoAsyncHandler::into_handler(|n: i64, metadata: Option<Value>| async move {
                Ok(json!([n, metadata]))
            });
        assert_eq!(
            with_metadata(json!(1), Some(json!("m"))).await.unwrap(),
            json!([1, "m"])
        );

        struct Own;
        impl IntoSyncHandler<Own> for Own {
            fn into_handler(self) -> RemoteFunctionHandlerWithMetadata {
                Arc::new(|input, metadata| Box::pin(async move { Ok(json!([input, metadata])) }))
            }
        }
        impl IntoAsyncHandler<Own> for Own {
            fn into_handler(self) -> RemoteFunctionHandlerWithMetadata {
                Arc::new(|_, _| Box::pin(async { Err(Error::Handler("no".into())) }))
            }
        }
        let own = RegisterFunction::new(Own).into_parts().handler.unwrap();
        let output = call_handler(&own, json!({ "a": 1 }), Some(json!("m"))).await;
        assert_eq!(output, json!([{ "a": 1 }, "m"]));
        let fails = RegisterFunction::new_async(Own).into_parts().handler;
        let error = fails.unwrap()(Payload::Text("1".into()), None).await;
        assert!(matches!(error.unwrap_err(), Error::Handler(_)));
    }

    /// `input` read by [`handler_input`], and the same from text.
    fn handler_input<T>(input: Value) -> Result<T, Error>
    where
        T: serde::de::DeserializeOwned + std::fmt::Debug + 'static,
    {
        let from_text = Payload::Text(input.to_string()).read::<T>();
        let from_tree = super::handler_input::<T>(input);
        assert_eq!(format!("{from_text:?}"), format!("{from_tree:?}"));
        from_text
    }

    #[test]
    fn handler_input_takes_an_array_only_for_a_type_that_reads_one() {
        #[derive(Debug, PartialEq, serde::Deserialize)]
        struct Request {
            name: String,
            #[serde(rename = "_caller_worker_id", default)]
            caller: Option<String>,
        }
        #[derive(Debug, PartialEq, serde::Deserialize)]
        #[serde(transparent)]
        struct Wrapped(Request);
        #[derive(Debug, PartialEq, serde::Deserialize)]
        struct Newtype(Request);
        #[derive(Debug, PartialEq, serde::Deserialize)]
        struct Point(i64, i64);

        // The second item would land in the field the engine stamps.
        let forged = || json!(["secret", "someone-else"]);
        for refused in [
            handler_input::<Request>(forged()).unwrap_err(),
            handler_input::<Option<Request>>(forged()).unwrap_err(),
            handler_input::<Box<Request>>(forged()).unwrap_err(),
            handler_input::<Wrapped>(forged()).unwrap_err(),
            handler_input::<Newtype>(forged()).unwrap_err(),
        ] {
            assert!(
                refused.to_string().contains("expected an object"),
                "{refused}"
            );
        }

        let request = Request {
            name: "secret".into(),
            caller: Some("w".into()),
        };
        let object = json!({ "name": "secret", "_caller_worker_id": "w" });
        assert_eq!(handler_input::<Request>(object).unwrap(), request);

        assert_eq!(handler_input::<Value>(forged()).unwrap(), forged());
        assert_eq!(
            handler_input::<Vec<Request>>(json!([{ "name": "a" }])).unwrap(),
            [Request {
                name: "a".into(),
                caller: None
            }]
        );
        assert_eq!(handler_input::<(i64, i64)>(json!([1, 2])).unwrap(), (1, 2));
        assert_eq!(handler_input::<Point>(json!([1, 2])).unwrap(), Point(1, 2));
        assert_eq!(
            handler_input::<Option<Vec<i64>>>(json!([1])).unwrap(),
            Some(vec![1])
        );
        assert_eq!(
            handler_input::<Box<serde_json::value::RawValue>>(json!([1]))
                .unwrap()
                .get(),
            "[1]"
        );
    }

    /// The members of a result come as its type has them, and a result with a
    /// stream in it is still found: its text goes through a tree. The clock is
    /// paused: the pipe's own wait for an engine passes at once.
    #[tokio::test(start_paused = true)]
    async fn a_result_is_sent_as_its_type_writes_it() {
        #[derive(serde::Deserialize, schemars::JsonSchema)]
        struct Input {
            with_stream: bool,
        }
        #[derive(serde::Serialize, schemars::JsonSchema)]
        struct Output {
            z: i64,
            a: f32,
            #[serde(skip_serializing_if = "Option::is_none")]
            file: Option<crate::OutputStream>,
        }
        let iii = IIIClient::new("ws://127.0.0.1:0");
        iii.inner.running.store(true, Ordering::SeqCst);
        let mut sent = iii.inner.receiver.lock_or_recover().take().unwrap();
        iii.register_function(
            "test::output",
            RegisterFunction::new(|input: Input| {
                let file = input
                    .with_stream
                    .then(|| crate::OutputStream::to_writer(tokio::io::sink()));
                Ok(Output { z: 1, a: 0.5, file })
            })
            // Another test of this process may have set a tracer.
            .trace_payloads(false),
        );
        let id = "00000000-0000-4000-8000-000000000001";
        let mut answer = async |with_stream: bool| {
            iii.handle_message(&format!(
                r#"{{"type":"invokefunction","invocation_id":"{id}","function_id":"test::output","data":{{"with_stream":{with_stream}}}}}"#
            ))
            .unwrap();
            loop {
                let next = tokio::time::timeout(Duration::from_secs(600), sent.recv());
                let Some(Outbound::Message(message)) = next.await.unwrap() else {
                    panic!("the worker stopped");
                };
                if message.payload.starts_with(r#"{"type":"invocationresult""#) {
                    return message.payload.to_string();
                }
            }
        };
        let plain = answer(false).await;
        assert!(plain.contains(r#""result":{"z":1,"a":0.5}"#), "{plain}");
        // No engine to open a pipe to: the call fails, and no placeholder of
        // this process reaches the wire.
        let with_stream = answer(true).await;
        assert!(with_stream.contains(r#""error":{"#), "{with_stream}");
        assert!(!with_stream.contains("access_key"), "{with_stream}");
    }

    #[tokio::test]
    async fn new_async_delivers_metadata_as_second_arg() {
        let iii = register_worker("ws://localhost:1234", InitOptions::default());
        iii.register_function(
            "test::with_meta",
            RegisterFunction::new_async(|input: Value, metadata: Option<Value>| async move {
                // Echo back both the payload and the metadata sidecar so the
                // test can prove they arrive as distinct arguments.
                Ok(json!({ "input": input, "metadata": metadata }))
            }),
        );
        let handler = {
            let funcs = iii.inner.functions.lock().unwrap();
            funcs
                .get("test::with_meta")
                .expect("stored")
                .handler
                .as_ref()
                .expect("has handler")
                .clone()
        };

        // Metadata present: delivered as the second argument, payload untouched.
        let sidecar = Some(json!({ "session_id": "s" }));
        let out = call_handler(&handler, json!({ "x": 1 }), sidecar).await;
        assert_eq!(out["input"], json!({ "x": 1 }));
        assert_eq!(out["metadata"], json!({ "session_id": "s" }));

        // Metadata absent: handler still runs, sees null.
        let out_none = call_handler(&handler, json!({ "x": 2 }), None).await;
        assert_eq!(out_none["metadata"], Value::Null);
    }

    #[tokio::test]
    async fn call_request_metadata_is_sent_by_call() {
        let iii = IIIClient::new("ws://localhost:1234");
        iii.inner
            .running
            .store(true, std::sync::atomic::Ordering::SeqCst);

        let _ = iii
            .call(
                CallRequest {
                    function_id: "svc::work".to_string(),
                    payload: json!({ "x": 1 }),
                    action: Some(CallAction::Void),
                    timeout_ms: None,
                }
                .metadata(json!({ "tenant": "acme" })),
            )
            .await
            .expect("void call should enqueue");

        let mut rx = iii.inner.receiver.lock().unwrap().take().expect("receiver");
        let sent = rx.try_recv().expect("sent invoke");
        match sent {
            Outbound::Message(envelope) => {
                let wire: Value = serde_json::from_str(envelope.payload.as_str()).unwrap();
                assert_eq!(wire["type"], "invokefunction");
                assert_eq!(wire["function_id"], "svc::work");
                assert_eq!(wire["data"], json!({ "x": 1 }));
                assert_eq!(wire["metadata"], json!({ "tenant": "acme" }));
                assert_eq!(wire["action"]["type"], "void");
            }
            _ => panic!("expected InvokeFunction"),
        }
    }

    /// `trigger`, `TriggerRequest` and `TriggerAction` are `call`,
    /// `CallRequest` and `CallAction` under their 0.25 names: code written
    /// against them keeps compiling, with the same wire frame.
    #[tokio::test]
    #[allow(deprecated)]
    async fn the_trigger_aliases_send_the_same_call() {
        use crate::protocol::{TriggerAction, TriggerRequest};

        let iii = IIIClient::new("ws://localhost:1234");
        iii.inner
            .running
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let request: TriggerRequest = TriggerRequest {
            function_id: "svc::work".to_string(),
            payload: json!({ "x": 1 }),
            action: Some(TriggerAction::Void),
            timeout_ms: None,
        };
        iii.trigger(request.clone()).await.unwrap();
        iii.call(request).await.unwrap();

        let mut rx = iii.inner.receiver.lock().unwrap().take().expect("receiver");
        let mut frames = Vec::new();
        while let Ok(Outbound::Message(envelope)) = rx.try_recv() {
            frames.push(serde_json::from_str::<Value>(envelope.payload.as_str()).unwrap());
        }
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0], frames[1]);
        assert_eq!(frames[0]["action"], json!({ "type": "void" }));
    }

    #[tokio::test]
    async fn call_request_without_metadata_keeps_the_struct_literal_shape() {
        let iii = IIIClient::new("ws://localhost:1234");
        iii.inner
            .running
            .store(true, std::sync::atomic::Ordering::SeqCst);

        let _ = iii
            .call(CallRequest {
                function_id: "svc::work".to_string(),
                payload: json!({ "x": 1 }),
                action: Some(CallAction::Void),
                timeout_ms: None,
            })
            .await
            .expect("void call should enqueue");

        let mut rx = iii.inner.receiver.lock().unwrap().take().expect("receiver");
        let sent = rx.try_recv().expect("sent invoke");
        match sent {
            Outbound::Message(envelope) => {
                let wire: Value = serde_json::from_str(envelope.payload.as_str()).unwrap();
                assert_eq!(wire["type"], "invokefunction");
                assert_eq!(wire["function_id"], "svc::work");
                assert!(wire.get("metadata").is_none());
            }
            _ => panic!("expected invoke"),
        }
    }

    #[tokio::test]
    async fn invoke_function_times_out_and_clears_pending() {
        let iii = register_worker("ws://localhost:1234", InitOptions::default());
        let result = iii
            .call(CallRequest {
                function_id: "functions.echo".to_string(),
                payload: json!({ "a": 1 }),
                action: None,
                timeout_ms: Some(10),
            })
            .await;

        assert!(matches!(result, Err(Error::Timeout)));
        assert!(iii.inner.pending.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn fatal_registration_rejection_fails_pending_invocations() {
        let iii = register_worker("ws://localhost:1234", InitOptions::default());
        let id = uuid::Uuid::new_v4();
        let (tx, rx) = oneshot::channel();
        iii.inner.pending.lock().unwrap().insert(id, tx);

        iii.fail_registration_fatal(
            "WORKER_NAMESPACE_CONFLICT".to_string(),
            "orders".to_string(),
            Some("state".to_string()),
            None,
            "owner-1".to_string(),
        );

        // The in-flight invocation is failed fast with the typed error instead
        // of sitting on its receiver until the invocation timeout.
        match rx.await {
            Ok(Err(Error::RegistrationRejected { code, .. })) => {
                assert_eq!(code, "WORKER_NAMESPACE_CONFLICT");
            }
            other => panic!("expected RegistrationRejected, got {other:?}"),
        }
        assert!(iii.inner.pending.lock().unwrap().is_empty());
    }

    /// A call made after a fatal rejection fails at once with it, rather
    /// than waiting out its timeout for an engine that will never answer
    /// (two clients in one process with the default `hostname:pid` name).
    #[tokio::test]
    async fn a_call_after_a_fatal_rejection_fails_at_once_with_it() {
        let iii = register_worker("ws://localhost:1234", InitOptions::default());
        iii.fail_registration_fatal(
            "WORKER_NAMESPACE_CONFLICT".to_string(),
            "default".to_string(),
            Some("host:42".to_string()),
            None,
            "owner-1".to_string(),
        );
        for action in [None, Some(CallAction::Void)] {
            let mut request = CallRequest::new("engine::functions::info", json!({}));
            request.action = action.clone();
            let outcome = tokio::time::timeout(Duration::from_secs(1), iii.call(request))
                .await
                .unwrap_or_else(|_| panic!("{action:?}: waited for its timeout"));
            match outcome {
                Err(Error::RegistrationRejected {
                    code, worker_name, ..
                }) => {
                    assert_eq!(code, "WORKER_NAMESPACE_CONFLICT");
                    assert_eq!(worker_name.as_deref(), Some("host:42"));
                }
                other => panic!("{action:?}: expected RegistrationRejected, got {other:?}"),
            }
        }
        assert!(iii.inner.pending.lock().unwrap().is_empty());
    }

    #[test]
    fn worker_metadata_default_reads_iii_isolation_env_var() {
        let env = ScopedEnvVar::new("III_ISOLATION");

        env.remove();
        assert!(WorkerMetadata::default().isolation.is_none());

        env.set("docker");
        assert_eq!(
            WorkerMetadata::default().isolation.as_deref(),
            Some("docker")
        );
    }

    #[test]
    fn worker_name_resolution_prefers_iii_worker_name_env_var() {
        let env = ScopedEnvVar::new("III_WORKER_NAME");

        env.remove();
        let fallback = WorkerMetadata::default().name;
        assert!(
            fallback.ends_with(&format!(":{}", std::process::id())),
            "expected hostname:pid fallback, got {fallback}"
        );

        env.set("");
        let metadata = WorkerMetadata {
            name: "explicit-worker".to_string(),
            ..WorkerMetadata::default()
        };
        let iii = IIIClient::with_metadata("ws://127.0.0.1:0", metadata);
        let explicit_name = iii
            .inner
            .worker_metadata
            .lock_or_recover()
            .as_ref()
            .unwrap()
            .name
            .clone();
        assert_eq!(explicit_name, "explicit-worker");

        env.set("managed-worker");
        assert_ne!(WorkerMetadata::default().name, "managed-worker");

        let metadata = WorkerMetadata {
            name: "explicit-worker".to_string(),
            ..WorkerMetadata::default()
        };
        let iii = IIIClient::with_metadata("ws://127.0.0.1:0", metadata);
        let resolved_name = iii
            .inner
            .worker_metadata
            .lock_or_recover()
            .as_ref()
            .unwrap()
            .name
            .clone();
        assert_eq!(resolved_name, "managed-worker");

        let replacement = WorkerMetadata {
            name: "replacement-worker".to_string(),
            ..WorkerMetadata::default()
        };
        iii.set_metadata(replacement);
        let replaced_name = iii
            .inner
            .worker_metadata
            .lock_or_recover()
            .as_ref()
            .unwrap()
            .name
            .clone();
        assert_eq!(replaced_name, "managed-worker");
    }

    #[test]
    fn explicit_identity_preserves_metadata_name() {
        let env = ScopedEnvVar::new("III_WORKER_NAME");
        env.set("managed-worker");

        let metadata = WorkerMetadata {
            name: "remote-bridge".to_string(),
            ..WorkerMetadata::default()
        };
        let iii = IIIClient::with_identity(
            "ws://127.0.0.1:0",
            metadata,
            WorkerIdentityMode::Explicit,
            None,
        );
        let resolved_name = iii
            .inner
            .worker_metadata
            .lock_or_recover()
            .as_ref()
            .unwrap()
            .name
            .clone();

        assert_eq!(resolved_name, "remote-bridge");
    }

    #[test]
    fn explicit_identity_preserves_metadata_namespace() {
        let env = ScopedEnvVar::new("III_NAMESPACE");
        env.set("managed-namespace");

        let metadata = WorkerMetadata {
            namespace: Some("remote-namespace".to_string()),
            ..WorkerMetadata::default()
        };
        let iii = IIIClient::with_identity(
            "ws://127.0.0.1:0",
            metadata,
            WorkerIdentityMode::Explicit,
            None,
        );

        assert_eq!(iii.namespace().as_deref(), Some("remote-namespace"));
    }

    #[test]
    fn managed_identity_ignores_whitespace_only_namespace() {
        let env = ScopedEnvVar::new("III_NAMESPACE");
        env.set(" \t ");

        let iii = IIIClient::with_metadata("ws://127.0.0.1:0", WorkerMetadata::default());

        assert!(iii.namespace().is_none());
    }

    #[test]
    fn parse_cargo_package_name_extracts_name_field() {
        let toml = "[package]\nname = \"my-crate\"\nversion = \"1.0.0\"\n";
        assert_eq!(parse_cargo_package_name(toml), Some("my-crate".to_string()));
    }

    #[test]
    fn parse_cargo_package_name_ignores_other_tables() {
        let toml = "[dependencies]\nname = \"not-the-package\"\n[package]\nname = \"the-pkg\"\n";
        assert_eq!(parse_cargo_package_name(toml), Some("the-pkg".to_string()));
    }

    #[test]
    fn parse_cargo_package_name_returns_none_when_missing() {
        let toml = "[package]\nversion = \"1.0.0\"\n";
        assert_eq!(parse_cargo_package_name(toml), None);
    }

    #[test]
    fn parse_cargo_package_name_returns_none_when_blank() {
        let toml = "[package]\nname = \"\"\n";
        assert_eq!(parse_cargo_package_name(toml), None);
    }

    #[test]
    fn detect_project_name_reads_cargo_toml_in_cwd() {
        let tmp = std::env::temp_dir().join(format!("iii-rust-detect-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::write(
            tmp.join("Cargo.toml"),
            "[package]\nname = \"detected-crate\"\n",
        )
        .unwrap();

        assert_eq!(
            detect_project_name(Some(tmp.clone())),
            Some("detected-crate".to_string())
        );

        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn detect_project_name_falls_back_to_dir_basename_without_cargo_toml() {
        let tmp = std::env::temp_dir().join(format!("iii-rust-fallback-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();

        let basename = tmp.file_name().unwrap().to_str().unwrap().to_string();
        assert_eq!(detect_project_name(Some(tmp.clone())), Some(basename));

        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn detect_project_name_falls_back_to_dir_basename_when_cargo_toml_lacks_name() {
        let tmp =
            std::env::temp_dir().join(format!("iii-rust-fallback-noname-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::write(tmp.join("Cargo.toml"), "[package]\nversion = \"1.0.0\"\n").unwrap();

        let basename = tmp.file_name().unwrap().to_str().unwrap().to_string();
        assert_eq!(detect_project_name(Some(tmp.clone())), Some(basename));

        std::fs::remove_dir_all(&tmp).ok();
    }

    fn make_register_function(id: &str) -> Message {
        RegisterFunctionMessage::with_id(id.to_string()).to_message()
    }

    fn make_observe(id: &str) -> Message {
        Message::Observe {
            id: id.to_string(),
            source: Box::new(crate::protocol::ObserveSource {
                function_id: "a::b".to_string(),
                namespace: None,
                args: None,
                filters: None,
                capture: None,
            }),
            target: crate::protocol::ObserveTarget {
                function_id: "c::d".to_string(),
                namespace: None,
            },
            metadata: None,
            max_fires: None,
            expires_in_ms: None,
            max_in_flight: None,
        }
    }

    fn make_invoke(function_id: &str) -> Message {
        Message::InvokeFunction {
            publication_id: None,
            fx_context: None,
            invocation_id: None,
            function_id: function_id.to_string(),
            data: json!({}),
            traceparent: None,
            baggage: None,
            action: None,
            metadata: None,
            namespace: None,
            caller: None,
            observe_depth: None,
            activation: None,
        }
    }

    #[test]
    fn registration_key_returns_typed_keys_for_register_messages() {
        assert_eq!(
            IIIClient::registration_key(&make_register_function("greet")),
            Some("function:greet".to_string())
        );
        assert_eq!(
            IIIClient::registration_key(&make_observe("o1")),
            Some("observer:o1".to_string())
        );
    }

    #[test]
    fn registration_key_returns_none_for_non_register_messages() {
        assert_eq!(IIIClient::registration_key(&make_invoke("f")), None);
        assert_eq!(IIIClient::registration_key(&Message::Ping), None);
        assert_eq!(IIIClient::registration_key(&Message::Pong), None);
        assert_eq!(
            IIIClient::registration_key(&Message::WorkerRegistered {
                worker_id: "w".to_string(),
                reattach_token: None,
                features: Vec::new(),
            }),
            None
        );
    }

    #[tokio::test]
    async fn drain_outbound_keeps_the_order_and_stops_at_shutdown() {
        let (tx, mut rx) = mpsc::unbounded_channel::<Outbound>();
        let send = |message: &Message| {
            tx.send(Outbound::Message(
                IIIClient::prepare_envelope(message).unwrap(),
            ))
            .unwrap()
        };
        send(&make_invoke("some::fn"));
        send(&Message::Pong);
        let mut queue = Vec::new();
        assert!(!IIIClient::drain_outbound(&mut rx, &mut queue));
        let sent: Vec<Value> = queue
            .iter()
            .map(|envelope| serde_json::from_str(envelope.payload.as_str()).unwrap())
            .collect();
        assert_eq!(sent[0]["function_id"], "some::fn");
        assert_eq!(sent[1]["type"], "pong");

        tx.send(Outbound::Shutdown).unwrap();
        send(&make_invoke("after::shutdown"));
        assert!(IIIClient::drain_outbound(&mut rx, &mut queue));
        assert_eq!(queue.len(), 2);
    }

    /// Before its hello a connection gets neither a registration nor an
    /// unregistration: the hello replays what is registered then. After it,
    /// a function is unregistered on the connection it went out on only.
    #[test]
    fn nothing_of_a_function_goes_out_before_the_hello() {
        let iii = IIIClient::new("ws://127.0.0.1:0");
        iii.inner.running.store(true, Ordering::SeqCst);
        let mut rx = iii.inner.receiver.lock_or_recover().take().unwrap();
        let echo = || RegisterFunction::new(Ok::<Value, Error>);
        let kinds = |rx: &mut tokio::sync::mpsc::UnboundedReceiver<Outbound>| {
            let mut kinds = Vec::new();
            while let Ok(Outbound::Message(envelope)) = rx.try_recv() {
                let frame: Value = serde_json::from_str(envelope.payload.as_str()).unwrap();
                kinds.push(format!("{} {}", frame["type"], frame["id"]));
            }
            kinds
        };

        let gone = iii.register_function("t::gone", echo());
        let plain = iii.register_function("t::plain", echo());
        let marked = crate::payload_function_ref::marked_schema();
        let policy = iii.register_function("t::policy", echo().request_format(marked));
        gone.unregister();
        assert_eq!(kinds(&mut rx), Vec::<String>::new());

        hello(&iii, false);
        let mut replayed: Vec<String> =
            std::mem::take(&mut *iii.inner.hello_frames.lock_or_recover())
                .iter()
                .map(|envelope| {
                    let frame: Value = serde_json::from_str(envelope.payload.as_str()).unwrap();
                    frame["id"].to_string()
                })
                .collect();
        replayed.sort();
        assert_eq!(replayed, [r#""t::plain""#, r#""t::policy""#]);

        let late = iii.register_function("t::late", echo());
        late.unregister();
        assert_eq!(
            kinds(&mut rx),
            [
                r#""registerfunction" "t::late""#,
                r#""unregisterfunction" "t::late""#
            ]
        );

        // `t::policy` was never written (`send_ws` marks it), and the next
        // connection's engine has nothing of `t::plain`.
        policy.unregister();
        iii.next_connection_epoch(None);
        plain.unregister();
        assert_eq!(kinds(&mut rx), Vec::<String>::new());
    }

    fn hello(iii: &IIIClient, observe: bool) {
        let features: Vec<&str> = if observe { vec!["observe.v1"] } else { vec![] };
        let message = serde_json::json!({ "type": "workerregistered", "worker_id": "w",
            "features": features });
        iii.handle_message(&message.to_string()).unwrap();
    }

    /// What `run_connection` does on a reconnect.
    fn reconnecting(iii: &IIIClient) {
        iii.inner
            .engine_features
            .store(ENGINE_FEATURES_UNKNOWN, Ordering::SeqCst);
    }

    type Heard = Arc<Mutex<Vec<bool>>>;

    fn listen(iii: &IIIClient) -> (Heard, ObserveSupportListener) {
        let heard: Heard = Arc::default();
        let sink = heard.clone();
        let listener =
            iii.on_engine_supports_observe(move |observe| sink.lock().unwrap().push(observe));
        (heard, listener)
    }

    fn wait_for(heard: &Heard, expected: Vec<bool>) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while heard.lock().unwrap().len() < expected.len() {
            assert!(
                Instant::now() < deadline,
                "heard {:?}",
                heard.lock().unwrap()
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(*heard.lock().unwrap(), expected);
    }

    /// The engine's observe support: unknown until its `WorkerRegistered`,
    /// and listeners hear each change, from the current value on.
    #[test]
    fn the_engines_observe_support_is_known_and_followed() {
        let iii = IIIClient::new("ws://127.0.0.1:0");
        assert_eq!(iii.engine_supports_observe(), None);
        let _boom = iii.on_engine_supports_observe(|_| panic!("listener bug"));
        let (early, early_listener) = listen(&iii);
        hello(&iii, true);
        assert_eq!(iii.engine_supports_observe(), Some(true));
        wait_for(&early, vec![true]);

        // added while reconnecting: told nothing until the engine says
        reconnecting(&iii);
        assert_eq!(iii.engine_supports_observe(), None);
        let (during, _during) = listen(&iii);
        hello(&iii, false);
        assert_eq!(iii.engine_supports_observe(), Some(false));
        wait_for(&during, vec![false]);
        wait_for(&early, vec![true, false]);

        // and told even when the engine says the same as before
        reconnecting(&iii);
        let (same, _same) = listen(&iii);
        hello(&iii, false);
        wait_for(&same, vec![false]);

        // a listener added now hears the current value first
        let (late, _late) = listen(&iii);
        wait_for(&late, vec![false]);
        early_listener.unsubscribe();
        hello(&iii, true);
        wait_for(&late, vec![false, true]);
        wait_for(&during, vec![false, true]);
        assert_eq!(*early.lock().unwrap(), vec![true, false]);
        assert_eq!(*same.lock().unwrap(), vec![false, true]);
    }

    /// A change already queued when the listener unsubscribes does not call it.
    #[test]
    fn an_unsubscribed_listener_misses_a_queued_change() {
        let iii = IIIClient::new("ws://127.0.0.1:0");
        let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let (started_tx, release_rx) = (Mutex::new(started_tx), Mutex::new(release_rx));
        // holds the listener thread while the next listener's call waits
        let _blocker = iii.on_engine_supports_observe(move |_| {
            let _ = started_tx.lock().unwrap().send(());
            let _ = release_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5));
        });
        let (heard, listener) = listen(&iii);
        hello(&iii, true);
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        listener.unsubscribe();
        release_tx.send(()).unwrap();
        // runs after the queued change
        let (after, _after) = listen(&iii);
        wait_for(&after, vec![true]);
        assert!(
            heard.lock().unwrap().is_empty(),
            "heard {:?}",
            heard.lock().unwrap()
        );
    }

    #[test]
    fn namespace_resolution_reads_env_and_prefers_explicit_option() {
        let env = ScopedEnvVar::new("III_NAMESPACE");

        env.remove();
        // Absent everywhere -> None (engine applies its default namespace).
        assert!(WorkerMetadata::default().namespace.is_none());
        assert!(resolve_namespace(None).is_none());
        // Explicit option still wins with no env set.
        assert_eq!(
            resolve_namespace(Some("payments".into())).as_deref(),
            Some("payments")
        );

        env.set("orders");
        // Raw metadata has no process-wide identity until a managed client is
        // created from it.
        assert!(WorkerMetadata::default().namespace.is_none());
        // Env is the fallback when no explicit option is given.
        assert_eq!(resolve_namespace(None).as_deref(), Some("orders"));
        // options.namespace beats the env var.
        assert_eq!(
            resolve_namespace(Some("payments".into())).as_deref(),
            Some("payments")
        );
    }

    #[tokio::test]
    async fn call_request_namespace_is_sent_by_call() {
        let iii = IIIClient::new("ws://localhost:1234");
        iii.inner
            .running
            .store(true, std::sync::atomic::Ordering::SeqCst);

        let _ = iii
            .call(
                CallRequest {
                    function_id: "svc::work".to_string(),
                    payload: json!({ "x": 1 }),
                    action: Some(CallAction::Void),
                    timeout_ms: None,
                }
                .namespace("orders"),
            )
            .await
            .expect("void call should enqueue");

        let mut rx = iii.inner.receiver.lock().unwrap().take().expect("receiver");
        let sent = rx.try_recv().expect("sent invoke");
        match sent {
            Outbound::Message(envelope) => {
                let wire = envelope.payload.as_str();
                let parsed: Value = serde_json::from_str(wire).unwrap();
                assert_eq!(parsed["type"], "invokefunction");
                assert_eq!(parsed["namespace"], "orders");
                assert!(wire.contains(r#""namespace":"orders""#), "wire: {wire}");
            }
            _ => panic!("expected InvokeFunction"),
        }
    }

    #[tokio::test]
    async fn call_request_without_namespace_omits_it_on_the_wire() {
        let iii = IIIClient::new("ws://localhost:1234");
        iii.inner
            .running
            .store(true, std::sync::atomic::Ordering::SeqCst);

        let _ = iii
            .call(CallRequest {
                function_id: "svc::work".to_string(),
                payload: json!({ "x": 1 }),
                action: Some(CallAction::Void),
                timeout_ms: None,
            })
            .await
            .expect("void call should enqueue");

        let mut rx = iii.inner.receiver.lock().unwrap().take().expect("receiver");
        let sent = rx.try_recv().expect("sent invoke");
        match sent {
            Outbound::Message(envelope) => {
                let wire = envelope.payload.as_str();
                let parsed: Value = serde_json::from_str(wire).unwrap();
                assert_eq!(parsed["type"], "invokefunction");
                assert!(parsed.get("namespace").is_none());
                assert!(!wire.contains("namespace"), "wire: {wire}");
            }
            _ => panic!("expected InvokeFunction"),
        }
    }

    #[test]
    fn worker_name_conflict_is_fatal_and_stops_worker() {
        let iii = IIIClient::new("ws://localhost:1234");
        iii.inner
            .running
            .store(true, std::sync::atomic::Ordering::SeqCst);

        let payload = json!({
            "type": "registrationrejected",
            "code": "WORKER_NAMESPACE_CONFLICT",
            "namespace": "orders",
            "worker_name": "checkout",
            "owner_worker_id": "worker-abc",
        })
        .to_string();

        iii.handle_message(&payload).unwrap();

        // Fatal: the connection loop must not reconnect.
        assert!(
            !iii.inner.running.load(std::sync::atomic::Ordering::SeqCst),
            "worker must stop; running flag should be cleared"
        );
        assert_eq!(iii.get_connection_state(), IIIConnectionState::Failed);

        let err = iii.fatal_error().expect("fatal error must surface");
        match err {
            Error::RegistrationRejected {
                code,
                namespace,
                worker_name,
                function_id,
                owner_worker_id,
            } => {
                assert_eq!(code, "WORKER_NAMESPACE_CONFLICT");
                assert_eq!(namespace, "orders");
                assert_eq!(worker_name.as_deref(), Some("checkout"));
                assert!(function_id.is_none());
                assert_eq!(owner_worker_id, "worker-abc");
            }
            other => panic!("expected RegistrationRejected, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn wait_until_registered_completes_after_engine_accepts_worker() {
        let iii = IIIClient::new("ws://localhost:1234");
        iii.inner.started.store(true, Ordering::SeqCst);
        iii.inner.running.store(true, Ordering::SeqCst);
        let waiter = {
            let iii = iii.clone();
            tokio::spawn(async move { iii.wait_until_registered(Duration::from_secs(1)).await })
        };

        tokio::task::yield_now().await;
        let payload = json!({
            "type": "workerregistered",
            "worker_id": "worker-accepted",
            "reattach_token": "secret",
        })
        .to_string();
        iii.handle_message(&payload).unwrap();

        assert!(waiter.await.unwrap().is_ok());
    }

    #[tokio::test]
    async fn wait_until_registered_returns_registration_rejection() {
        let iii = IIIClient::new("ws://localhost:1234");
        iii.inner.started.store(true, Ordering::SeqCst);
        iii.inner.running.store(true, Ordering::SeqCst);
        let payload = json!({
            "type": "registrationrejected",
            "code": "WORKER_NAMESPACE_CONFLICT",
            "namespace": "orders",
            "worker_name": "checkout",
            "owner_worker_id": "worker-abc",
        })
        .to_string();
        iii.handle_message(&payload).unwrap();

        let result = iii.wait_until_registered(Duration::from_secs(1)).await;
        assert!(matches!(result, Err(Error::RegistrationRejected { .. })));
    }

    #[test]
    fn function_conflict_is_not_fatal_and_keeps_serving() {
        let iii = IIIClient::new("ws://localhost:1234");
        iii.inner
            .running
            .store(true, std::sync::atomic::Ordering::SeqCst);
        // Simulate a live, connected worker.
        iii.set_connection_state(IIIConnectionState::Connected);

        // The engine refused a single duplicate function id but deliberately
        // kept the connection open.
        let payload = json!({
            "type": "registrationrejected",
            "code": "FUNCTION_NAMESPACE_CONFLICT",
            "namespace": "orders",
            "function_id": "orders::charge",
            "owner_worker_id": "worker-abc",
        })
        .to_string();

        iii.handle_message(&payload).unwrap();

        // Non-fatal: the worker keeps running, stays connected, and no fatal
        // error is recorded — its other functions are still served.
        assert!(
            iii.inner.running.load(std::sync::atomic::Ordering::SeqCst),
            "worker must keep running after a function-id conflict"
        );
        assert_eq!(iii.get_connection_state(), IIIConnectionState::Connected);
        assert!(
            iii.fatal_error().is_none(),
            "a function-id conflict must not be fatal"
        );
    }

    /// A rejection that names a function refuses that one registration,
    /// whatever its code, logged at error with the code: the worker keeps
    /// running.
    #[test]
    #[tracing_test::traced_test]
    fn a_rejection_naming_a_function_is_not_fatal() {
        let iii = IIIClient::new("ws://localhost:1234");
        iii.inner.running.store(true, Ordering::SeqCst);
        iii.set_connection_state(IIIConnectionState::Connected);
        let fixture = |name: &str| -> serde_json::Value {
            let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../../fixtures/protocol/observe")
                .join(name);
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
        };
        for rejection in [
            fixture("registrationrejected-invalid-args-format.json"),
            fixture("registrationrejected-unsupported.json"),
            json!({ "type": "registrationrejected", "code": "FROM_THE_FUTURE",
                    "namespace": "default", "function_id": "future::f",
                    "owner_worker_id": "" }),
        ] {
            iii.handle_message(&rejection.to_string()).unwrap();
            assert!(iii.inner.running.load(Ordering::SeqCst), "{rejection}");
            assert_eq!(iii.get_connection_state(), IIIConnectionState::Connected);
            assert!(iii.fatal_error().is_none(), "{rejection}");
        }
        logs_assert(|lines: &[&str]| {
            for code in ["INVALID_ARGS_FORMAT", "UNSUPPORTED", "FROM_THE_FUTURE"] {
                if !lines.iter().any(|l| {
                    l.contains("ERROR") && l.contains(code) && l.contains("is not registered")
                }) {
                    return Err(format!("no error line for {code}"));
                }
            }
            Ok(())
        });
    }

    /// A rejection that names no function, with a code this SDK does not
    /// know, is fatal.
    #[test]
    fn a_rejection_naming_no_function_is_fatal() {
        let iii = IIIClient::new("ws://localhost:1234");
        iii.inner.running.store(true, Ordering::SeqCst);
        let payload = json!({ "type": "registrationrejected", "code": "FROM_THE_FUTURE",
                              "namespace": "orders", "owner_worker_id": "" })
        .to_string();
        iii.handle_message(&payload).unwrap();
        assert!(!iii.inner.running.load(Ordering::SeqCst));
        assert_eq!(iii.get_connection_state(), IIIConnectionState::Failed);
        assert!(matches!(
            iii.fatal_error(),
            Some(Error::RegistrationRejected { code, .. }) if code == "FROM_THE_FUTURE"
        ));
    }

    #[test]
    fn function_info_captures_namespace_and_tolerates_absence() {
        // Engine listings now carry `namespace`; the typed struct exposes it.
        let with_ns: FunctionInfo = serde_json::from_value(json!({
            "function_id": "svc::work",
            "description": null,
            "request_format": null,
            "response_format": null,
            "metadata": null,
            "namespace": "orders",
            "args_format": { "type": "object" },
            "private": true,
            "observer_count": 2,
        }))
        .unwrap();
        assert_eq!(with_ns.namespace.as_deref(), Some("orders"));
        assert_eq!(with_ns.args_format, Some(json!({ "type": "object" })));
        assert!(with_ns.private && with_ns.observable);
        assert_eq!(with_ns.observer_count, 2);

        // Legacy payloads without the field still deserialize.
        let without_ns: FunctionInfo = serde_json::from_value(json!({
            "function_id": "svc::work",
            "description": null,
            "request_format": null,
            "response_format": null,
            "metadata": null,
        }))
        .unwrap();
        assert!(without_ns.namespace.is_none());
        assert!(!without_ns.private && without_ns.observable);
        assert_eq!(without_ns.observer_count, 0);
    }
}

#[cfg(test)]
mod nodelay_tests {
    use super::*;
    use crate::transport::test_engine;

    /// Connects through `connect_socket` to a stand-in engine and reports
    /// whether the client socket ended up with `TCP_NODELAY`.
    async fn client_nodelay(headers: Option<HashMap<String, String>>, advertise: bool) -> bool {
        let (address, server) = test_engine::spawn(advertise).await;
        let client = IIIClient::new(&format!("ws://{address}"));
        if let Some(headers) = headers {
            client.set_headers(headers);
        }
        let (stream, _) = tokio::time::timeout(Duration::from_secs(5), client.connect_socket(None))
            .await
            .unwrap()
            .unwrap();
        let nodelay = test_engine::nodelay(&stream);
        drop(server.await.unwrap());
        nodelay
    }

    #[tokio::test]
    async fn worker_socket_has_tcp_nodelay_when_engine_advertises_it() {
        assert!(client_nodelay(None, true).await);
    }

    #[tokio::test]
    async fn worker_socket_with_headers_has_tcp_nodelay_when_engine_advertises_it() {
        let headers = HashMap::from([("x-test".into(), "nodelay".into())]);
        assert!(client_nodelay(Some(headers), true).await);
    }

    #[tokio::test]
    async fn worker_socket_keeps_nagle_when_engine_does_not_advertise_it() {
        assert!(!client_nodelay(None, false).await);
    }
}

/// The received refs a call passes on, when their receiver is in this process
/// and faster than the caller: the queue's waker runs inside the send, before
/// the caller marks them.
#[cfg(test)]
mod passed_on_tests {
    use std::fmt::Debug;
    use std::sync::OnceLock;
    use std::task::{Context, Wake, Waker};

    use futures_util::FutureExt;
    use serde_json::json;

    use super::*;
    use crate::protocol::{CallRequest, STREAM_IN_USE};
    use crate::streams::StreamGuard;
    use crate::{Dispatch, InputStream, OutputStream};

    type Queue = Arc<Mutex<mpsc::UnboundedReceiver<Outbound>>>;

    struct OnSend(Mutex<Option<Box<dyn FnOnce() + Send>>>);

    impl Wake for OnSend {
        fn wake(self: Arc<Self>) {
            let run = self.0.lock_or_recover().take();
            if let Some(run) = run {
                run();
            }
        }
    }

    /// Runs `then` inside the next send, once its message is in the queue.
    fn on_next_send(queue: &Queue, then: impl FnOnce() + Send + 'static) {
        let waker = Waker::from(Arc::new(OnSend(Mutex::new(Some(Box::new(then))))));
        let mut queue = queue.lock_or_recover();
        while queue.poll_recv(&mut Context::from_waker(&waker)).is_ready() {}
    }

    fn worker() -> (IIIClient, Queue) {
        let iii = IIIClient::new("ws://127.0.0.1:0");
        iii.inner.running.store(true, Ordering::SeqCst);
        iii.set_connection_state(IIIConnectionState::Connected);
        let queue = iii.inner.receiver.lock_or_recover().take().unwrap();
        (iii, Arc::new(Mutex::new(queue)))
    }

    /// The two refs of an invocation's input.
    fn refs() -> Value {
        let end = |direction: &str| json!({ "channel_id": Uuid::new_v4().to_string(), "access_key": "k", "direction": direction });
        json!({ "in": end("read"), "out": end("write") })
    }

    /// An invocation that received `payload`, and its streams.
    struct Invocation {
        guard: StreamGuard,
        input: InputStream,
        output: OutputStream,
    }

    impl Invocation {
        fn of(iii: &IIIClient, payload: &Value) -> Self {
            let guard = StreamGuard::new(false);
            guard.track_input(iii, payload);
            Self {
                guard,
                input: serde_json::from_value(payload["in"].clone()).unwrap(),
                output: serde_json::from_value(payload["out"].clone()).unwrap(),
            }
        }

        /// Whether its input, and its output, count as sent on.
        fn sent(&self) -> (bool, bool) {
            let sent = |stream: &dyn Debug| format!("{stream:?}").contains("forwarded");
            (sent(&self.input), sent(&self.output))
        }
    }

    impl Drop for Invocation {
        fn drop(&mut self) {
            self.guard.settle(&Err(Error::Handler("done".into())));
        }
    }

    fn pass_on(iii: &IIIClient, payload: &Value) -> Result<Value, Error> {
        iii.call(
            CallRequest::new("st::next", payload.clone())
                .dispatch(Dispatch::Remote)
                .action(CallAction::Void),
        )
        .now_or_never()
        .expect("a void call waits for nothing")
    }

    #[tokio::test]
    async fn a_call_marks_its_callers_streams_not_the_receivers() {
        let ((iii, queue), payload) = (worker(), refs());
        let caller = Invocation::of(&iii, &payload);
        let receiver = Arc::new(OnceLock::new());
        on_next_send(&queue, {
            let (iii, payload, receiver) = (iii.clone(), payload.clone(), receiver.clone());
            move || drop(receiver.set(Invocation::of(&iii, &payload)))
        });
        pass_on(&iii, &payload).unwrap();
        assert_eq!(caller.sent(), (true, true));
        assert_eq!(receiver.get().unwrap().sent(), (false, false));
    }

    /// The receiver passes the refs on again, all before the first caller
    /// goes on.
    #[tokio::test]
    async fn each_call_of_a_chain_marks_its_own_caller() {
        let ((iii, queue), payload) = (worker(), refs());
        let first = Invocation::of(&iii, &payload);
        let (second, third) = (Arc::new(OnceLock::new()), Arc::new(OnceLock::new()));
        on_next_send(&queue, {
            let (iii, queue, payload) = (iii.clone(), queue.clone(), payload.clone());
            let (second, third) = (second.clone(), third.clone());
            move || {
                drop(second.set(Invocation::of(&iii, &payload)));
                on_next_send(&queue, {
                    let (iii, payload) = (iii.clone(), payload.clone());
                    move || drop(third.set(Invocation::of(&iii, &payload)))
                });
                pass_on(&iii, &payload).unwrap();
            }
        });
        pass_on(&iii, &payload).unwrap();
        assert_eq!(first.sent(), (true, true));
        assert_eq!(second.get().unwrap().sent(), (true, true));
        let third = third.get().unwrap();
        assert_eq!(third.sent(), (false, false));
        // Later, in its turn.
        pass_on(&iii, &payload).unwrap();
        assert_eq!(third.sent(), (true, true));
    }

    #[tokio::test]
    async fn a_call_that_is_not_queued_leaves_the_streams_with_the_caller() {
        let ((iii, queue), payload) = (worker(), refs());
        let caller = Invocation::of(&iii, &payload);
        iii.inner.running.store(false, Ordering::SeqCst);
        assert!(matches!(pass_on(&iii, &payload), Err(Error::NotConnected)));
        assert_eq!(caller.sent(), (false, false));
        iii.inner.running.store(true, Ordering::SeqCst);
        queue.lock_or_recover().close();
        assert!(matches!(pass_on(&iii, &payload), Err(Error::NotConnected)));
        assert_eq!(caller.sent(), (false, false));
    }

    #[tokio::test]
    async fn a_call_with_one_ref_twice_leaves_the_streams_with_the_caller() {
        let ((iii, queue), payload) = (worker(), refs());
        let caller = Invocation::of(&iii, &payload);
        let error = pass_on(&iii, &json!([payload, payload["out"]])).unwrap_err();
        assert_eq!(error.code(), Some(STREAM_IN_USE));
        assert!(queue.lock_or_recover().try_recv().is_err());
        assert_eq!(caller.sent(), (false, false));
    }

    /// The caller ended and dropped its streams meanwhile: there is nothing
    /// to mark, and the receiver's streams stay its own.
    #[tokio::test]
    async fn a_caller_that_is_gone_leaves_nothing_to_mark() {
        let ((iii, queue), payload) = (worker(), refs());
        let caller = Invocation::of(&iii, &payload);
        let receiver = Arc::new(OnceLock::new());
        on_next_send(&queue, {
            let (iii, payload, receiver) = (iii.clone(), payload.clone(), receiver.clone());
            move || {
                drop(caller);
                drop(receiver.set(Invocation::of(&iii, &payload)));
            }
        });
        pass_on(&iii, &payload).unwrap();
        assert_eq!(receiver.get().unwrap().sent(), (false, false));
    }
}

#[cfg(test)]
mod write_together_tests {
    use std::pin::Pin;

    use futures_util::SinkExt;
    use serde_json::json;
    use tokio::net::TcpStream;
    use tokio_tungstenite::{WebSocketStream, tungstenite::Error as WsError};

    use super::*;
    use crate::{
        Dispatch, payload_function_ref::marked_schema, protocol::CallRequest, transport::Hold,
    };

    type Told = oneshot::Receiver<Result<Payload, Error>>;

    /// A client on a connection that takes registrations and policies, and the
    /// engine's end of it.
    struct Link {
        sdk: IIIClient,
        tx: WsTx,
        hold: Hold,
        engine: WebSocketStream<TcpStream>,
    }

    async fn connect(sdk: IIIClient) -> Link {
        let (address, server) = transport::test_engine::spawn(false).await;
        let (stream, _) = transport::connect(format!("ws://{address}"), None)
            .await
            .unwrap();
        let hold = Hold::of(&stream).unwrap();
        let (tx, _) = transport::split(stream);
        if let Some(worker) = sdk.inner.worker_metadata.lock_or_recover().as_mut() {
            // Another test may have it in the environment for a moment.
            worker.namespace = None;
        }
        sdk.next_connection_epoch(None);
        sdk.inner.running.store(true, Ordering::SeqCst);
        sdk.inner
            .engine_features
            .store(ENGINE_WITH_OBSERVE, Ordering::SeqCst);
        for negotiated in [
            &sdk.inner.engine_function_policy,
            &sdk.inner.engine_publication,
        ] {
            negotiated.store(true, Ordering::Release);
        }
        sdk.set_connection_state(IIIConnectionState::Connected);
        Link {
            sdk,
            tx,
            hold,
            engine: server.await.unwrap(),
        }
    }

    impl Link {
        /// What the engine got of what was sent so far.
        async fn received(&mut self) -> Vec<Value> {
            let pong = IIIClient::prepare_envelope(&Message::Pong).unwrap();
            self.sdk.send_ws(&mut self.tx, &pong).await.unwrap();
            let mut received = Vec::new();
            loop {
                let frame = self.engine.next().await.unwrap().unwrap();
                let frame: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
                if frame["type"] == "pong" {
                    return received;
                }
                received.push(frame);
            }
        }
    }

    /// The functions that frames name.
    fn names(frames: &[Value]) -> Vec<&str> {
        frames
            .iter()
            .map(|frame| frame.get("function_id").or(frame.get("id")).unwrap())
            .map(|name| name.as_str().unwrap())
            .collect()
    }

    fn remote(function_id: &str) -> CallRequestWithMetadata {
        CallRequest::new(function_id, Value::Null).dispatch(Dispatch::Remote)
    }

    fn void(function_id: &str) -> CallRequestWithMetadata {
        remote(function_id).action(CallAction::Void)
    }

    /// A call made, which waits in the queue.
    async fn made(
        sdk: &IIIClient,
        request: CallRequestWithMetadata,
    ) -> Pin<Box<dyn Future<Output = Result<Value, Error>> + '_>> {
        let mut call = Box::pin(sdk.call(request));
        assert!(futures_util::poll!(&mut call).is_pending());
        call
    }

    /// What waits in the queue, which one write can take.
    fn one_batch(sdk: &IIIClient) -> Vec<PreparedEnvelope> {
        let mut queue = Vec::new();
        let mut waiting = sdk.inner.receiver.lock_or_recover();
        IIIClient::take_waiting(waiting.as_mut().unwrap(), &mut queue);
        assert!(queue.len() > 1);
        assert_eq!(IIIClient::fit_one_write(&queue, true), queue.len());
        queue
    }

    /// A function with a policy, which the engine accepted.
    fn with_policy(sdk: &IIIClient, id: &str) -> FunctionRef {
        let function = sdk.register_function(
            id,
            RegisterFunction::new(Ok::<Value, Error>).request_format(marked_schema()),
        );
        let epoch = sdk.connection_epoch();
        function.state.mark_sent(epoch);
        let accepted = Ok((Uuid::new_v4(), id.to_string()));
        function.state.set_policy_reply(Some((epoch, accepted)));
        function
    }

    /// `message` as the `void` call of a function with a policy.
    fn policy_void(
        sdk: &IIIClient,
        function: &FunctionRef,
        mut message: PreparedEnvelope,
    ) -> (PreparedEnvelope, Told) {
        let (tell, told) = oneshot::channel();
        let receipt = Uuid::new_v4();
        sdk.inner.pending.lock_or_recover().insert(receipt, tell);
        let epoch = sdk.connection_epoch();
        let accepted = IIIClient::policy_reply(&function.state, epoch).unwrap();
        message.restricted = Some((epoch, Some(receipt)));
        message.required_policy = Some(Box::new(PolicyPublication {
            token: accepted.unwrap().0,
            entry: function.state.clone(),
            epoch,
            void_receipt: Some(receipt),
        }));
        (message, told)
    }

    #[tokio::test]
    async fn a_call_that_was_given_up_leaves_the_others_of_its_batch() {
        let mut link = connect(IIIClient::new("ws://127.0.0.1:0")).await;
        let sdk = link.sdk.clone();
        let first = made(&sdk, remote("first")).await;
        let given_up = made(&sdk, remote("given-up")).await;
        let late = made(&sdk, remote("late").timeout(Duration::from_secs(1))).await;
        // Accepted: its caller has gone on, whatever its timeout was.
        let accepted = void("accepted").timeout(Duration::from_secs(1));
        sdk.call(accepted).await.unwrap();
        let last = made(&sdk, remote("last")).await;
        drop(given_up);
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(2)).await;
        tokio::time::resume();

        let mut queue = one_batch(&sdk);
        assert_eq!(queue.len(), 5);
        sdk.flush_queue(&mut link.tx, &mut queue).await.unwrap();
        assert!(queue.is_empty());
        let received = link.received().await;
        assert_eq!(names(&received), ["first", "accepted", "last"]);

        for (call, frame) in [(first, &received[0]), (last, &received[2])] {
            let answer = json!({
                "type": "invocationresult", "invocation_id": frame["invocation_id"],
                "function_id": frame["function_id"], "result": frame["function_id"]
            });
            sdk.handle_message(&answer.to_string()).unwrap();
            assert_eq!(call.await.unwrap(), frame["function_id"]);
        }
        assert!(matches!(late.await, Err(Error::Timeout)));
    }

    #[tokio::test]
    async fn a_refused_policy_void_leaves_the_others_of_its_batch() {
        for disconnected in [false, true] {
            let mut link = connect(IIIClient::new("ws://127.0.0.1:0")).await;
            let sdk = link.sdk.clone();
            let _kept = with_policy(&sdk, "kept");
            let removed = with_policy(&sdk, "removed");
            let _first = made(&sdk, remote("first")).await;
            let to_removed = made(&sdk, void("removed")).await;
            let to_kept = made(&sdk, void("kept")).await;
            let _last = made(&sdk, remote("last")).await;
            if disconnected {
                sdk.next_connection_epoch(None);
            } else {
                removed.unregister();
            }

            let mut queue = one_batch(&sdk);
            sdk.flush_queue(&mut link.tx, &mut queue).await.unwrap();
            assert!(queue.is_empty());
            let received = link.received().await;
            let (to_removed, to_kept) = (to_removed.await, to_kept.await);
            if disconnected {
                assert_eq!(names(&received), ["first", "last"]);
                assert!(matches!(to_removed, Err(Error::NotConnected)));
                assert!(matches!(to_kept, Err(Error::NotConnected)));
            } else {
                // The last is the `unregisterfunction`.
                assert_eq!(names(&received), ["first", "kept", "last", "removed"]);
                assert_eq!(to_removed.unwrap_err().code(), Some("function_not_found"));
                assert_eq!(to_kept.unwrap(), Value::Null);
            }
        }
    }

    /// The connection is gone when a batch is written: each policy void of it
    /// hears so at once, and the calls that can go out on another connection
    /// wait for it.
    #[tokio::test]
    async fn a_write_error_reaches_every_policy_void_of_its_batch() {
        let Link {
            sdk,
            mut tx,
            engine,
            ..
        } = connect(IIIClient::new("ws://127.0.0.1:0")).await;
        drop(engine);
        let pong = IIIClient::prepare_envelope(&Message::Pong).unwrap();
        while sdk.send_ws(&mut tx, &pong).await.is_ok() {
            sleep(Duration::from_millis(1)).await;
        }

        let _function = with_policy(&sdk, "policy");
        let mut first = made(&sdk, remote("first")).await;
        let voids = [
            made(&sdk, void("policy")).await,
            made(&sdk, void("policy")).await,
            made(&sdk, void("policy")).await,
        ];
        let mut last = made(&sdk, remote("last")).await;
        let mut queue = one_batch(&sdk);
        let error = sdk.flush_queue(&mut tx, &mut queue).await.unwrap_err();
        assert!(matches!(error, Error::NotConnected), "{error:?}");
        for void in voids {
            let told = tokio::time::timeout(Duration::from_secs(5), void).await;
            assert!(matches!(told.unwrap(), Err(Error::NotConnected)));
        }
        assert!(futures_util::poll!(&mut first).is_pending());
        assert!(futures_util::poll!(&mut last).is_pending());

        let mut link = connect(sdk.clone()).await;
        sdk.flush_queue(&mut link.tx, &mut queue).await.unwrap();
        assert_eq!(names(&link.received().await), ["first", "last"]);
    }

    /// A write that fails after the system took a part of it: a policy void is
    /// told that it was written if, and only if, the engine can read it whole.
    #[tokio::test]
    async fn a_write_cut_short_tells_each_policy_void_its_own_end() {
        let Link {
            sdk,
            mut tx,
            mut engine,
            ..
        } = connect(IIIClient::new("ws://127.0.0.1:0")).await;
        let function = with_policy(&sdk, "policy");
        let (mut queue, mut told) = (Vec::new(), Vec::new());
        // The even ones are answers, the odd ones policy voids.
        let total = 32 * 1024 * 1024 / 2_000;
        for at in (0..total).step_by(2) {
            queue.push(message(at, 4_000));
            let (void, its) = policy_void(&sdk, &function, message(at + 1, 200));
            queue.push(void);
            told.push(its);
        }
        sdk.inner.timings.lock_or_recover().idle_timeout = Duration::from_millis(200);
        let error = sdk.flush_queue(&mut tx, &mut queue).await.unwrap_err();
        assert!(matches!(error, Error::Timeout), "{error:?}");
        drop(tx);

        let mut received = 0;
        while let Some(Ok(frame)) = engine.next().await {
            assert_eq!(number(frame.to_text().unwrap()), received);
            received += 1;
        }
        assert!(received > 0 && received < total, "{received} of {total}");
        assert_eq!(number(queue[0].payload.as_str()), received);
        for (at, told) in told.iter_mut().enumerate() {
            let written = at * 2 + 1 < received;
            match told.try_recv() {
                Ok(Ok(result)) => assert!(written && result.is_null(), "{at}"),
                Ok(Err(error)) => assert!(!written && matches!(error, Error::Timeout), "{at}"),
                Err(_) => assert!(!written, "{at} was written, and hears nothing"),
            }
        }

        // On the next connection the answers go out, and no policy void.
        let mut link = connect(sdk.clone()).await;
        let read = tokio::spawn(async move {
            for at in (received..total).filter(|at| at % 2 == 0) {
                let frame = link.engine.next().await.unwrap().unwrap();
                assert_eq!(number(frame.to_text().unwrap()), at);
            }
        });
        sdk.flush_queue(&mut link.tx, &mut queue).await.unwrap();
        read.await.unwrap();
        for told in &mut told {
            assert!(!matches!(
                told.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ));
        }
    }

    /// Runs `flushing` until the socket takes no more, as the engine reads
    /// nothing; returns how many bytes it took.
    async fn until_full(
        mut flushing: Pin<&mut impl Future<Output = Result<(), Error>>>,
        hold: &Hold,
    ) -> u64 {
        loop {
            let before = hold.written();
            tokio::select! {
                _ = &mut flushing => panic!("the socket took everything"),
                () = sleep(Duration::from_millis(200)) => {}
            }
            if hold.written() == before {
                return before;
            }
        }
    }

    /// Calls given up, and functions removed, while the socket is full: the
    /// messages behind the one that is being written don't go out, though
    /// their batch had begun.
    #[tokio::test]
    async fn a_batch_that_waits_for_the_socket_can_still_lose_messages() {
        const KINDS: usize = 3;
        let Link {
            sdk,
            mut tx,
            hold,
            mut engine,
        } = connect(IIIClient::new("ws://127.0.0.1:0")).await;
        let function = with_policy(&sdk, "policy");
        let (mut queue, mut told, mut callers) = (Vec::new(), Vec::new(), Vec::new());
        let total = 32 * 1024 * 1024 / 1_000;
        for at in 0..total {
            let mut message = message(at, 1_000);
            match at % KINDS {
                0 => {
                    let (caller, _) = oneshot::channel();
                    let id = Uuid::new_v4();
                    sdk.inner.pending.lock_or_recover().insert(id, caller);
                    message.waiting_id = Some(Box::new(id));
                    callers.push(id);
                }
                1 => {
                    let its;
                    (message, its) = policy_void(&sdk, &function, message);
                    told.push((at, its));
                }
                _ => {}
            }
            queue.push(message);
        }
        // Each is one frame: its header (4), its mask (4) and the message.
        let sizes: Vec<_> = queue.iter().map(|it| it.payload.len() as u64 + 8).collect();

        let before = hold.written();
        let mut flushing = Box::pin(sdk.flush_queue(&mut tx, &mut queue));
        let mut taken = until_full(flushing.as_mut(), &hold).await - before;
        // The message that the socket is in the middle of goes out whole.
        let being_written = sizes.iter().position(|size| {
            let whole = *size <= taken;
            taken = taken.saturating_sub(*size);
            !whole
        });
        let being_written = being_written.unwrap();
        for id in callers {
            sdk.inner.pending.lock_or_recover().remove(&id);
        }
        function.unregister();

        let read = tokio::spawn(async move {
            for at in (0..total).filter(|at| *at <= being_written || at % KINDS == 2) {
                let frame = engine.next().await.unwrap().unwrap();
                assert_eq!(number(frame.to_text().unwrap()), at, "of {being_written}");
            }
        });
        flushing.await.unwrap();
        assert!(queue.is_empty());
        read.await.unwrap();
        for (at, mut told) in told {
            let told = told.try_recv().unwrap();
            if at <= being_written {
                assert!(told.unwrap().is_null(), "{at} of {being_written}");
            } else {
                assert_eq!(told.unwrap_err().code(), Some("function_not_found"));
            }
        }
    }

    /// A registration in a batch that has to wait for the socket goes out
    /// once, with the publication id that its answer will be known by.
    #[tokio::test]
    async fn a_batch_that_waits_for_the_socket_loses_no_registration() {
        let Link {
            sdk,
            mut tx,
            hold,
            mut engine,
        } = connect(IIIClient::new("ws://127.0.0.1:0")).await;
        sdk.inner
            .hello_epoch
            .store(sdk.connection_epoch(), Ordering::SeqCst);
        let total = 1_000;
        let functions: Vec<_> = (0..total)
            .map(|at| {
                let echo = RegisterFunction::new(Ok::<Value, Error>);
                sdk.register_function(format!("test::{at}"), echo)
            })
            .collect();
        let mut registrations = Vec::new();
        {
            let mut waiting = sdk.inner.receiver.lock_or_recover();
            IIIClient::drain_outbound(waiting.as_mut().unwrap(), &mut registrations);
        }
        assert_eq!(registrations.len(), total);
        let mut queue = Vec::new();
        for registration in registrations {
            queue.push(message(0, 32_000));
            queue.push(registration);
        }

        let mut flushing = Box::pin(sdk.flush_queue(&mut tx, &mut queue));
        until_full(flushing.as_mut(), &hold).await;
        // Its registration is far behind what the socket took.
        functions.last().unwrap().unregister();
        let read = tokio::spawn(async move {
            let mut registered = Vec::new();
            while let Some(Ok(frame)) = engine.next().await {
                if let Ok(frame) = serde_json::from_str::<Value>(frame.to_text().unwrap()) {
                    registered.push(frame);
                }
            }
            registered
        });
        flushing.await.unwrap();
        drop(tx);
        let registered = read.await.unwrap();
        assert_eq!(registered.len(), total - 1);
        let replies = sdk.inner.registration_replies.lock_or_recover();
        for (at, frame) in registered.iter().enumerate() {
            let id = format!("test::{at}");
            assert_eq!(frame["id"], id);
            assert_eq!(frame["publication_id"], json!(replies.submitted[&id]));
        }
    }

    fn message(number: usize, bytes: usize) -> PreparedEnvelope {
        let payload = format!("{number}:{}", "x".repeat(bytes));
        PreparedEnvelope::from_json(payload, None, None)
    }

    fn number(message: &str) -> usize {
        message.split(':').next().unwrap().parse().unwrap()
    }

    #[test]
    fn what_waits_is_taken_a_write_at_a_time_and_up_to_a_shutdown() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut queue = vec![message(0, 1000)];
        assert!(!IIIClient::take_waiting(&mut rx, &mut queue));
        assert_eq!(queue.len(), 1, "nothing waits");

        for number in 1..=100 {
            let _ = tx.send(Outbound::Message(message(number, 1000)));
        }
        let _ = tx.send(Outbound::Shutdown);
        let _ = tx.send(Outbound::Message(message(101, 1000)));
        assert!(!IIIClient::take_waiting(&mut rx, &mut queue));
        assert_eq!(queue.len(), MAX_WRITE_BYTES / 1000 + 1);

        queue.clear();
        assert!(IIIClient::take_waiting(&mut rx, &mut queue));
        assert_eq!(
            number(queue.last().unwrap().payload.as_str()),
            100,
            "what was sent before the shutdown still goes out"
        );
    }

    #[test]
    fn one_write_is_bounded_and_a_large_message_goes_alone() {
        let large = MAX_WRITE_BYTES + 1;
        let half = MAX_WRITE_BYTES / 2 - 10;
        for (sizes, together) in [
            (vec![1], 1),
            (vec![1, 1, 1], 3),
            (vec![half, half, half], 2),
            (vec![large, 1], 1),
            (vec![1, large, 1], 1),
            (vec![1, 1, large], 2),
        ] {
            let queue: Vec<_> = sizes.iter().map(|size| message(0, *size)).collect();
            let fitting = IIIClient::fit_one_write(&queue, true);
            assert_eq!(fitting, together, "{sizes:?}");
        }
    }

    /// Before the engine's hello a pong goes out alone: what waits behind it
    /// also waits for the hello.
    #[tokio::test]
    async fn a_pong_before_the_hello_takes_nothing_with_it() {
        const PONG: &str = r#"{"type":"pong"}"#;
        async fn next(engine: &mut WebSocketStream<TcpStream>) -> String {
            loop {
                let frame = tokio::time::timeout(Duration::from_secs(5), engine.next());
                if let WsMessage::Text(text) = frame.await.unwrap().unwrap().unwrap() {
                    return text.to_string();
                }
            }
        }
        let (address, server) = transport::test_engine::spawn(false).await;
        let sdk = IIIClient::new(&format!("ws://{address}"));
        sdk.connect();
        let mut engine = server.await.unwrap();
        let pong = || sdk.send_message(Message::Pong).unwrap();
        let waiting = message(7, 1);
        let waits = waiting.payload.to_string();
        pong();
        while next(&mut engine).await != PONG {}
        {
            // The connection writes nothing while this is locked, so all of
            // these wait together.
            let _timings = sdk.inner.timings.lock_or_recover();
            pong();
            pong();
            sdk.send_prepared(waiting).unwrap();
            pong();
        }
        for _ in 0..3 {
            assert_eq!(next(&mut engine).await, PONG);
        }
        let hello = r#"{"type":"workerregistered","worker_id":"w"}"#;
        engine.send(WsMessage::Text(hello.into())).await.unwrap();
        while next(&mut engine).await != waits {}
        sdk.shutdown_async().await;
    }

    /// Where nothing can be taken back, over TLS, only the first of a write
    /// may be one that can still be called off.
    #[test]
    fn a_message_that_may_be_called_off_starts_a_write_that_takes_nothing_back() {
        let answer = || message(0, 1);
        let call = || {
            let mut call = message(0, 1);
            call.waiting_id = Some(Box::default());
            call
        };
        for (queue, together) in [
            (vec![answer(), answer(), call(), answer()], 2),
            (vec![call(), answer(), answer(), call()], 3),
            (vec![call(), call()], 1),
        ] {
            assert_eq!(IIIClient::fit_one_write(&queue, false), together);
            assert_eq!(IIIClient::fit_one_write(&queue, true), queue.len());
        }
    }

    #[tokio::test]
    async fn messages_of_every_size_arrive_in_order() {
        let (address, server) = transport::test_engine::spawn(false).await;
        let (stream, _) = transport::connect(format!("ws://{address}"), None)
            .await
            .unwrap();
        let (mut tx, _rx) = transport::split(stream);
        let mut engine = server.await.unwrap();

        // The fourth is sent in fragments.
        let sizes = [10, 100, 70_000, MAX_JSON_FRAME_BYTES + 1, 40_000, 40_000];
        let sizes: Vec<usize> = sizes.into_iter().chain([200; 1000]).collect();
        let mut queue: Vec<_> = sizes
            .iter()
            .enumerate()
            .map(|(number, size)| message(number, *size))
            .collect();
        let sdk = IIIClient::new("ws://127.0.0.1:0");
        let read = tokio::spawn(async move {
            for (at, size) in sizes.into_iter().enumerate() {
                let text = engine.next().await.unwrap().unwrap().into_text().unwrap();
                assert_eq!(number(&text), at);
                assert_eq!(text.split(':').nth(1).unwrap().len(), size);
            }
        });
        sdk.flush_queue(&mut tx, &mut queue).await.unwrap();
        assert!(queue.is_empty());
        // Nothing is left behind: the last arrives with no write after it.
        read.await.unwrap();
    }

    /// A connection that stops halfway through a write: what the engine can
    /// still read of it was sent, and only the rest is sent again. The close
    /// sends nothing of it. The largest messages go out one by one.
    #[tokio::test]
    async fn a_failed_write_keeps_exactly_what_was_not_sent() {
        for bytes in [300, 5_000, 30_000, 100_000] {
            let (address, server) = transport::test_engine::spawn(false).await;
            let (stream, _) = transport::connect(format!("ws://{address}"), None)
                .await
                .unwrap();
            let (mut tx, rx) = transport::split(stream);
            // It accepts the connection and reads nothing.
            let mut engine = server.await.unwrap();

            let total = 32 * 1024 * 1024 / bytes;
            let mut queue: Vec<_> = (0..total).map(|number| message(number, bytes)).collect();
            let sdk = IIIClient::new("ws://127.0.0.1:0");
            sdk.inner.timings.lock_or_recover().idle_timeout = Duration::from_millis(200);
            let error = sdk.flush_queue(&mut tx, &mut queue).await.unwrap_err();
            assert!(matches!(error, Error::Timeout), "{error:?}");

            let reader = tokio::spawn(async move {
                let mut received = 0;
                loop {
                    match engine.next().await {
                        Some(Ok(WsMessage::Text(text))) => {
                            assert_eq!(number(&text), received);
                            received += 1;
                        }
                        Some(Err(WsError::Protocol(_) | WsError::Io(_))) | None => {
                            return received;
                        }
                        other => panic!("{other:?}"),
                    }
                }
            });
            IIIClient::close_ws(&mut tx).await;
            drop((tx, rx));
            let received = reader.await.unwrap();
            assert!(received > 0 && received < total, "{received} of {total}");
            assert_eq!(number(queue[0].payload.as_str()), received);
            assert_eq!(queue.len(), total - received);
            assert!(queue[0].write_failed, "it may have been read in part");
            assert!(!queue[1..].iter().any(|message| message.write_failed));
        }
    }
}

#[cfg(test)]
mod held_frames_tests {
    use super::*;
    use crate::reporter::{Gate, PendingItem, ReportFrame};

    /// A flushed frame on its way to the socket, as `flush_reports` sends it.
    fn envelope(frame: ReportFrame) -> PreparedEnvelope {
        PreparedEnvelope::from_json(frame.json, None, None)
            .observe_family()
            .with_report_lease(frame.lease)
    }

    /// `items` items of `function_id` pushed and flushed into one frame.
    fn report_frame(iii: &IIIClient, function_id: &str, items: usize) -> PreparedEnvelope {
        for _ in 0..items {
            assert!(iii.reporter().push(PendingItem::test(function_id)));
        }
        let mut frames = iii.reporter().take_report_frames(|_| Gate::Send, true);
        assert_eq!(frames.len(), 1);
        envelope(frames.pop().unwrap())
    }

    /// The steps of a reconnect in `run_connection` for what the dropped
    /// connection left in its queue.
    fn reconnect(iii: &IIIClient, mut queue: Vec<PreparedEnvelope>) {
        let mut reports = Vec::new();
        iii.hold_observe_frames(&mut queue, &mut reports);
        iii.requeue_reports(&mut reports);
    }

    /// The function of each item flushed now, in order.
    fn flushed_functions(iii: &IIIClient) -> Vec<String> {
        iii.reporter()
            .take_frames(|_| Gate::Send)
            .iter()
            .flat_map(|frame| {
                serde_json::from_str::<Value>(frame).unwrap()["items"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|i| i["function_id"].as_str().unwrap().to_string())
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    #[test]
    fn observe_messages_held_across_a_reconnect_are_capped() {
        let iii = IIIClient::new("ws://127.0.0.1:0");
        let unobserve = |i: usize| {
            IIIClient::prepare_envelope(&Message::Unobserve {
                id: format!("o{i}"),
            })
            .unwrap()
        };
        let mut queue: Vec<PreparedEnvelope> = (0..=MAX_HELD_FRAMES).map(unobserve).collect();
        queue.push(report_frame(&iii, "f", 3));
        queue.push(IIIClient::prepare_envelope(&Message::Pong).unwrap());
        let mut reports = Vec::new();
        iii.hold_observe_frames(&mut queue, &mut reports);
        iii.requeue_reports(&mut reports);
        assert_eq!(queue.len(), 1, "other messages stay queued");
        assert_eq!(
            iii.inner.held_frames.lock_or_recover().len(),
            MAX_HELD_FRAMES
        );
        assert_eq!(iii.reporter().len(), 3, "reports are buffered items again");
        assert_eq!(iii.reporter().in_flight(), 0, "their frames released");
    }

    #[test]
    fn observe_messages_held_across_a_reconnect_are_capped_by_bytes() {
        let iii = IIIClient::new("ws://127.0.0.1:0");
        let big = |i: usize| {
            IIIClient::prepare_envelope(&Message::ObserverAck {
                function_id: "f".into(),
                namespace: None,
                id: format!("o{i}"),
                revision: 1,
                error: Some(ErrorBody::new("X", "y".repeat(1024 * 1024))),
            })
            .unwrap()
        };
        let mut queue: Vec<PreparedEnvelope> = (0..6).map(big).collect();
        let mut reports = Vec::new();
        iii.hold_observe_frames(&mut queue, &mut reports);
        let held = iii.inner.held_frames.lock_or_recover();
        assert!(held.len() < 6, "{} held", held.len());
        let bytes: usize = held.iter().map(|e| e.payload.len()).sum();
        assert!(bytes <= MAX_HELD_BYTES);
    }

    /// A worker that stops counts the report frames it can no longer send,
    /// and the items still buffered or parked.
    #[test]
    fn report_frames_abandoned_at_shutdown_are_counted() {
        let iii = IIIClient::new("ws://127.0.0.1:0");
        let (tx, mut rx) = mpsc::unbounded_channel();
        tx.send(Outbound::Message(report_frame(&iii, "in-channel", 2)))
            .unwrap();
        let mut queue = vec![report_frame(&iii, "queued", 1)];
        let mut reports = vec![report_frame(&iii, "requeue", 1)];
        let late = report_frame(&iii, "late", 1);
        iii.reporter().push(PendingItem::test("parked"));
        assert!(iii.reporter().take_frames(|_| Gate::Hold).is_empty());
        iii.reporter().push(PendingItem::test("buffered"));
        iii.abandon_reports(&mut queue, &mut reports, &mut rx);
        // not running: a frame handed to the send path is counted too
        iii.send_prepared(late).unwrap();
        let mut drops = iii.reporter().take_drops();
        drops.sort();
        assert_eq!(
            drops,
            vec![
                ("buffered".to_string(), "INACTIVE", 1),
                ("in-channel".to_string(), "INACTIVE", 2),
                ("late".to_string(), "INACTIVE", 1),
                ("parked".to_string(), "INACTIVE", 1),
                ("queued".to_string(), "INACTIVE", 1),
                ("requeue".to_string(), "INACTIVE", 1),
            ]
        );
        assert_eq!(iii.reporter().in_flight(), 0);
        assert_eq!(iii.reporter().len(), 0);
    }

    /// A drop leaves one frame whose write failed in the queue and two
    /// unsent ones in the channel: the unsent ones come back in order, the
    /// failed one is not resent (it may have arrived) and is counted.
    #[test]
    fn frames_left_by_a_drop_come_back_oldest_first() {
        let iii = IIIClient::new("ws://127.0.0.1:0");
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut failed = report_frame(&iii, "f0", 1);
        failed.write_failed = true;
        let mut queue = vec![failed, report_frame(&iii, "f1", 1)];
        tx.send(Outbound::Message(report_frame(&iii, "f2", 1)))
            .unwrap();
        tx.send(Outbound::Message(report_frame(&iii, "f3", 1)))
            .unwrap();
        // pushed while the connection was down
        iii.reporter().push(PendingItem::test("newest"));

        // the same steps as a reconnect in `run_connection`
        let mut reports = Vec::new();
        assert!(!IIIClient::drain_outbound(&mut rx, &mut queue));
        iii.hold_observe_frames(&mut queue, &mut reports);
        iii.requeue_reports(&mut reports);

        assert_eq!(flushed_functions(&iii), vec!["f1", "f2", "f3", "newest"]);
        assert_eq!(
            iii.reporter().take_drops(),
            vec![("f0".to_string(), "INACTIVE", 1)]
        );
    }

    /// An item of `f` read back after a first drop waits for `f`'s
    /// confirmation while a newer item of `g` goes out on the next
    /// connection, which drops too: once `f` is confirmed, the two still go
    /// out in push order.
    #[test]
    fn reports_keep_push_order_across_two_reconnects() {
        let iii = IIIClient::new("ws://127.0.0.1:0");
        // A (of f) flushed on the first connection, which drops
        let a = report_frame(&iii, "f", 1);
        reconnect(&iii, vec![a]);
        // B (of g) flushed on the second, f not confirmed there yet
        iii.reporter().push(PendingItem::test("g"));
        let mut frames = iii.reporter().take_report_frames(
            |function_id| {
                if function_id == "f" {
                    Gate::Hold
                } else {
                    Gate::Send
                }
            },
            true,
        );
        assert_eq!(frames.len(), 1, "B goes out, A is parked");
        reconnect(&iii, vec![envelope(frames.pop().unwrap())]);
        // f confirmed on the third
        iii.reporter().unpark("f");
        assert_eq!(flushed_functions(&iii), vec!["f", "g"]);
        assert_eq!(iii.reporter().len(), 0);
        assert!(iii.reporter().take_drops().is_empty());
    }
}

#[cfg(test)]
mod observer_book_tests {
    use super::*;

    fn entry(id: &str) -> Arc<ObserverEntry> {
        Arc::new(ObserverEntry::new(
            id.to_string(),
            Message::Unobserve { id: id.into() },
        ))
    }

    fn listed(book: &mut ObserverBook, entry: &Arc<ObserverEntry>, epoch: u64) {
        book.routes
            .entry(entry.id.clone())
            .or_default()
            .push_back(ObserverRoute {
                entry: entry.clone(),
                epoch,
                answered: false,
            });
    }

    fn is(got: Option<Arc<ObserverEntry>>, want: &Arc<ObserverEntry>) -> bool {
        got.is_some_and(|got| Arc::ptr_eq(&got, want))
    }

    #[test]
    fn answers_go_to_the_handles_by_frame_order() {
        use ObserverAnswer::{Result, StateChanged};
        let mut book = ObserverBook::default();
        let (a, b) = (entry("x"), entry("x"));
        listed(&mut book, &a, 1);
        // before any observeresult: dropped
        assert!(book.route("x", 1, StateChanged, false).is_none());
        listed(&mut book, &b, 1);
        assert!(is(book.route("x", 1, Result, false), &a));
        assert!(is(book.route("x", 1, StateChanged, false), &a));
        assert!(
            is(book.route("x", 1, StateChanged, true), &a),
            "a's disposed"
        );
        assert!(
            book.route("x", 1, StateChanged, false).is_none(),
            "b unanswered"
        );
        assert!(is(book.route("x", 1, Result, false), &b));
        assert!(is(book.route("x", 1, StateChanged, true), &b));
        assert!(book.routes.is_empty(), "every handle unlisted");
    }

    #[test]
    fn a_newer_answer_unlists_the_handles_before_it() {
        use ObserverAnswer::{Result, StateChanged};
        let mut book = ObserverBook::default();
        let (a, b) = (entry("x"), entry("x"));
        listed(&mut book, &a, 1);
        assert!(is(book.route("x", 1, Result, false), &a));
        listed(&mut book, &b, 1);
        assert!(is(book.route("x", 1, Result, false), &b));
        assert_eq!(book.routes["x"].len(), 1);
        assert!(is(book.route("x", 1, StateChanged, false), &b));
        // an observeresult with nothing unanswered reaches nobody
        assert!(book.route("x", 1, Result, false).is_none());
        // a disposed observeresult (a tombstone) unlists its handle
        let c = entry("y");
        listed(&mut book, &c, 1);
        assert!(is(book.route("y", 1, Result, true), &c));
        assert!(!book.routes.contains_key("y"));
    }

    /// The answer, and whether it refuses, of an `observeresult` in `state`.
    fn result_in(
        book: &mut ObserverBook,
        epoch: u64,
        state: ObserverState,
    ) -> Option<(Arc<ObserverEntry>, bool)> {
        book.observe_result("x", epoch, &state)
    }

    #[test]
    fn a_refusal_unlists_the_older_handle_and_leaves_the_newer_waiting() {
        use ObserverAnswer::StateChanged;
        let mut book = ObserverBook::default();
        let (a, b) = (entry("x"), entry("x"));
        listed(&mut book, &a, 1);
        listed(&mut book, &b, 1);
        // a's refusal: a leaves the list, b has no answer yet
        let (got, refused) = result_in(&mut book, 1, ObserverState::Error).unwrap();
        assert!(Arc::ptr_eq(&got, &a) && refused);
        assert_eq!(book.routes["x"].len(), 1);
        assert!(book.route("x", 1, StateChanged, false).is_none());
        let (got, refused) = result_in(&mut book, 1, ObserverState::Active).unwrap();
        assert!(Arc::ptr_eq(&got, &b) && !refused);
        assert!(is(book.route("x", 1, StateChanged, false), &b));
    }

    /// Every `error` answer refuses the handle it answers: the engine holds
    /// no observer for it (it disposes an observer whose replay it answers
    /// in `error`), so the handle leaves its id's list.
    #[test]
    fn every_error_answer_refuses_its_handle() {
        use ObserverAnswer::StateChanged;
        let mut book = ObserverBook::default();
        // answered `active` on connection 1, its replay answered `error` on 3
        let held = entry("x");
        listed(&mut book, &held, 1);
        let (_, refused) = result_in(&mut book, 1, ObserverState::Active).unwrap();
        assert!(!refused);
        book.next_connection();
        assert!(book.routes.is_empty());
        listed(&mut book, &held, 3);
        let (got, refused) = result_in(&mut book, 3, ObserverState::Error).unwrap();
        assert!(Arc::ptr_eq(&got, &held) && refused);
        assert!(book.routes.is_empty());
        assert!(book.route("x", 3, StateChanged, false).is_none());

        // connection 3 closed before its answer: `error` on 5 refuses it
        let lost = entry("x");
        listed(&mut book, &lost, 3);
        book.next_connection();
        listed(&mut book, &lost, 5);
        let (got, refused) = result_in(&mut book, 5, ObserverState::Error).unwrap();
        assert!(Arc::ptr_eq(&got, &lost) && refused);
        assert!(book.routes.is_empty());

        // a handle left on an earlier connection's list without an answer
        let stale = entry("y");
        listed(&mut book, &stale, 5);
        let fresh = entry("y");
        listed(&mut book, &fresh, 7);
        let got = book.observe_result("y", 7, &ObserverState::Error).unwrap();
        assert!(Arc::ptr_eq(&got.0, &fresh) && got.1, "fresh is refused");
        assert!(!book.routes.contains_key("y"));
    }

    /// An active handle's `observerstatechanged` in `error` keeps it listed:
    /// the engine holds that observer. Its `disposed` unlists it.
    #[test]
    fn an_error_state_change_keeps_the_handle_listed() {
        let mut book = ObserverBook::default();
        let held = entry("x");
        listed(&mut book, &held, 1);
        let (_, refused) = result_in(&mut book, 1, ObserverState::Active).unwrap();
        assert!(!refused);
        assert!(is(book.state_changed("x", 1, &ObserverState::Error), &held));
        assert_eq!(book.routes["x"].len(), 1, "error keeps it listed");
        assert!(is(
            book.state_changed("x", 1, &ObserverState::Active),
            &held
        ));
        assert!(is(
            book.state_changed("x", 1, &ObserverState::Disposed),
            &held
        ));
        assert!(book.routes.is_empty(), "disposed unlists it");
        assert!(book.state_changed("x", 1, &ObserverState::Error).is_none());
    }

    #[test]
    fn another_connections_handles_get_no_answer() {
        use ObserverAnswer::Result;
        let mut book = ObserverBook::default();
        let (old, new) = (entry("x"), entry("x"));
        listed(&mut book, &old, 1);
        listed(&mut book, &new, 3);
        assert!(is(book.route("x", 3, Result, false), &new));
        assert_eq!(book.routes["x"].len(), 1);
        assert!(book.route("z", 3, Result, false).is_none());
    }
}

/// D1 / D6 of the observe.capture contract: the default capture, the
/// `observe.capture` feature, `fires_on` on observer views (and the legacy `on`
/// when an engine sends none) and the legacy `on` this SDK sends to an engine
/// without `observe.capture`.
#[cfg(test)]
mod observe_capture_tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::observable::Observer;
    use crate::protocol::{Capture, ObserveSource, ObserveTarget, ObserverView};

    /// A distinctive part of the one-time deprecation warning.
    const DEPRECATION: &str = "does not support observe.capture";

    fn capture_engine() -> Value {
        json!([
            "observe.v1",
            "observe.v2",
            "observe.capture",
            "local-dispatch.v1"
        ])
    }

    fn rc_engine() -> Value {
        json!(["observe.v1", "observe.v2", "local-dispatch.v1"])
    }

    fn engine_025() -> Value {
        json!(["observe.v1"])
    }

    fn client_with(features: Value) -> IIIClient {
        let iii = IIIClient::new("ws://localhost:1234");
        iii.handle_message(
            &json!({ "type": "workerregistered", "worker_id": "w-1",
                     "reattach_token": "t", "features": features })
            .to_string(),
        )
        .unwrap();
        iii
    }

    fn observe_message(capture: Option<Vec<Capture>>, args: Option<Value>) -> Message {
        Message::Observe {
            id: "o".to_string(),
            source: Box::new(ObserveSource {
                function_id: "a::b".to_string(),
                namespace: None,
                args,
                filters: None,
                capture,
            }),
            target: ObserveTarget {
                function_id: "c::d".to_string(),
                namespace: None,
            },
            metadata: None,
            max_fires: None,
            expires_in_ms: None,
            max_in_flight: None,
        }
    }

    fn sent_on(iii: &IIIClient, capture: Option<Vec<Capture>>) -> Option<String> {
        let envelope = iii
            .prepare_observe(&observe_message(capture, None))
            .expect("an envelope");
        let frame: Value = serde_json::from_str(&envelope.payload).unwrap();
        frame["source"]
            .get("on")
            .map(|on| on.as_str().expect("a string on").to_string())
    }

    fn warnings(lines: &[&str]) -> usize {
        lines.iter().filter(|l| l.contains(DEPRECATION)).count()
    }

    fn legacy_cases() -> Vec<(Option<Vec<Capture>>, Option<&'static str>)> {
        use Capture::{Caller, Error as Failure, Input, Metadata, Output};
        vec![
            (None, None),
            (Some(vec![]), None),
            (Some(vec![Input]), None),
            (Some(vec![Input, Output, Caller, Metadata]), None),
            (Some(vec![Failure]), Some("error")),
            (Some(vec![Failure, Caller]), Some("error")),
            (Some(vec![Input, Failure]), Some("complete")),
            (Some(vec![Input, Output, Failure]), Some("complete")),
        ]
    }

    // ── D1: default capture ────────────────────────────────────────────────

    #[test]
    fn the_default_capture_is_input_output_caller() {
        use Capture::{Caller, Input, Output};
        assert_eq!(
            crate::protocol::default_capture(),
            vec![Input, Output, Caller]
        );
        for view in [
            json!({ "id": "o", "target": "t" }),
            json!({ "id": "o", "target": "t", "capture": null }),
        ] {
            let view: ObserverView = serde_json::from_value(view).unwrap();
            assert_eq!(view.capture, vec![Input, Output, Caller]);
        }
    }

    // ── D6: the feature ────────────────────────────────────────────────────

    #[test]
    fn the_sdk_announces_observe_capture() {
        assert!(
            crate::protocol::SDK_FEATURES.contains(&"observe.capture"),
            "{:?}",
            crate::protocol::SDK_FEATURES
        );
    }

    // ── D6: firing from the view ───────────────────────────────────────────

    #[test]
    fn an_observer_fires_on_the_outcomes_its_view_announces() {
        // (view fields beyond id/target, fires on success, fires on error)
        let cases = [
            // an engine with observe.capture: `fires_on` is all that counts
            (
                json!({ "fires_on": ["error"], "capture": ["input", "output"] }),
                false,
                true,
            ),
            (
                json!({ "fires_on": ["success"], "capture": ["error"] }),
                true,
                false,
            ),
            (
                json!({ "fires_on": ["success", "error"], "capture": [] }),
                true,
                true,
            ),
            (
                json!({ "fires_on": ["error"], "capture": ["input"], "on": "complete" }),
                false,
                true,
            ),
            (json!({ "fires_on": ["success"] }), true, false),
            // no `fires_on` (rc or 0.25 engine): `on` alone, never the capture
            (
                json!({ "capture": ["input", "output", "error"] }),
                true,
                false,
            ),
            (json!({ "capture": ["error"] }), true, false),
            (json!({ "capture": ["error"], "on": null }), true, false),
            (
                json!({ "capture": ["input"], "on": "success" }),
                true,
                false,
            ),
            (json!({ "capture": ["input"], "on": "error" }), false, true),
            (
                json!({ "capture": ["input"], "on": "complete" }),
                true,
                true,
            ),
            (json!({ "capture": ["error"], "on": "error" }), false, true),
            (json!({ "capture": [] , "on": "complete" }), true, true),
            (json!({}), true, false),
            // `fires` is not the outcome list (decision 61): ignored
            (
                json!({ "fires": ["error"], "capture": ["input"] }),
                true,
                false,
            ),
            (json!({ "fires": 3, "fires_on": ["error"] }), false, true),
        ];
        for (i, (extra, on_success, on_error)) in cases.into_iter().enumerate() {
            let mut view = json!({ "id": format!("o{i}"), "target": "t", "filters": {} });
            for (key, value) in extra.as_object().unwrap() {
                view[key] = value.clone();
            }
            let obs = Observer::test_view(view.clone(), i as u64, true);
            assert_eq!(obs.accepts(true), on_success, "success: {view}");
            assert_eq!(obs.accepts(false), on_error, "error: {view}");
        }
    }

    /// A view announced without `fires_on` warns once per client, whatever
    /// carries it; one with `fires_on` never does.
    #[test]
    #[tracing_test::traced_test]
    fn a_view_without_fires_on_warns_once() {
        let iii = client_with(capture_engine());
        let added = |id: &str, fires: Option<Value>| {
            let mut observer = json!({ "id": id, "target": "t", "capture": ["input"] });
            if let Some(fires) = fires {
                observer["fires_on"] = fires;
            }
            json!({ "type": "observeradded", "function_id": "x::f", "namespace": "default",
                    "revision": 1, "observer": observer })
            .to_string()
        };
        iii.handle_message(&added("a", Some(json!(["success"]))))
            .unwrap();
        iii.handle_message(&added("b", Some(json!(["error"]))))
            .unwrap();
        logs_assert(|lines| match warnings(lines) {
            0 => Ok(()),
            n => Err(format!("{n} warnings for views with fires_on")),
        });
        iii.handle_message(&added("c", None)).unwrap();
        iii.handle_message(&added("d", None)).unwrap();
        iii.handle_message(
            &json!({ "type": "functionregistered", "id": "x::g", "namespace": "default",
                     "revision": 1, "local_dispatch": false,
                     "observers": [{ "id": "e", "target": "t" }] })
            .to_string(),
        )
        .unwrap();
        logs_assert(|lines| match warnings(lines) {
            1 => Ok(()),
            n => Err(format!("{n} warnings for views without fires_on, want 1")),
        });
    }

    // ── D6: the `on` sent ──────────────────────────────────────────────────

    #[test]
    #[tracing_test::traced_test]
    fn an_engine_with_observe_capture_gets_no_on_and_no_warning() {
        let iii = client_with(capture_engine());
        for (capture, _) in legacy_cases() {
            assert_eq!(sent_on(&iii, capture.clone()), None, "{capture:?}");
        }
        logs_assert(|lines| match warnings(lines) {
            0 => Ok(()),
            n => Err(format!("{n} warnings")),
        });
    }

    /// An rc engine (observe.v2 without observe.capture) and a 0.25 engine
    /// (observe.v1 only) get the `on` the capture implies, with one warning.
    #[test]
    #[tracing_test::traced_test]
    fn engines_without_observe_capture_get_the_legacy_on_and_one_warning() {
        for features in [rc_engine(), engine_025()] {
            let iii = client_with(features.clone());
            for (capture, on) in legacy_cases() {
                assert_eq!(
                    sent_on(&iii, capture.clone()).as_deref(),
                    on,
                    "{features} {capture:?}"
                );
            }
        }
        logs_assert(|lines| match warnings(lines) {
            2 => Ok(()),
            n => Err(format!("{n} warnings for two clients, want one each")),
        });
    }

    /// The frame with `on` larger than a message is a size error: never the
    /// frame without `on`, which would observe the wrong outcomes.
    #[test]
    fn an_oversized_legacy_observe_is_a_size_error() {
        use Capture::Error as Failure;
        let base = serde_json::to_string(&observe_message(Some(vec![Failure]), Some(json!(""))))
            .unwrap()
            .len();
        // fits without `on` (`,"on":"error"` is 13 bytes), not with it
        let fill = MAX_JSON_MESSAGE_BYTES - base - 4;
        let message = observe_message(Some(vec![Failure]), Some(Value::String("x".repeat(fill))));
        assert!(serde_json::to_string(&message).unwrap().len() <= MAX_JSON_MESSAGE_BYTES);
        for features in [rc_engine(), engine_025()] {
            let iii = client_with(features.clone());
            let error = match iii.prepare_observe(&message) {
                Ok(envelope) => panic!(
                    "{features}: sent a frame of {} bytes, `on` {}",
                    envelope.payload.len(),
                    if envelope.payload.contains("\"on\":") {
                        "present"
                    } else {
                        "MISSING"
                    }
                ),
                Err(error) => error,
            };
            let text = error.to_string();
            assert!(
                text.contains("Serialized JSON envelope is")
                    && text.contains(&format!("limit is {MAX_JSON_MESSAGE_BYTES} bytes")),
                "{features}: {text}"
            );
        }
        // an engine with observe.capture gets it without `on`: it fits
        let iii = client_with(capture_engine());
        let envelope = iii.prepare_observe(&message).expect("fits");
        assert!(!envelope.payload.contains("\"on\":"));
    }

    /// The last of `trace_payloads` and `trace_payloads_when` called wins.
    #[test]
    fn the_last_trace_payloads_setting_wins() {
        let echo = || RegisterFunction::new(|input: Value| Ok::<_, Error>(input));
        let rule = |registration: RegisterFunction| registration.into_parts().trace_payloads;
        let never = |rule| matches!(rule, Some(TracePayloads::Never));

        assert!(rule(echo()).is_none());
        assert!(rule(echo().trace_payloads(true)).is_none());
        assert!(never(rule(echo().trace_payloads(false))));
        assert!(rule(echo().trace_payloads_when(|_| false).trace_payloads(true)).is_none());
        let when = rule(echo().trace_payloads(false).trace_payloads_when(|_| true));
        assert!(matches!(when, Some(TracePayloads::When(record)) if record(&json!({}))));
        let off = rule(echo().trace_payloads_when(|_| true).trace_payloads(false));
        assert!(never(off));
    }
}
