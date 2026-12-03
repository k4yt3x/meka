use base64::Engine as _;

use super::*;

#[test]
fn decline_maps_to_decline_action() {
    match ElicitationResponse::Decline.into_result().action {
        ElicitationAction::Decline => {}
        other => panic!("expected Decline, got {other:?}"),
    }
}

#[test]
fn an_accept_carries_its_content_into_the_result() {
    let content = serde_json::json!({"k": "v"});
    let result = ElicitationResponse::Accept {
        content: Some(content.clone()),
    }
    .into_result();
    assert!(matches!(result.action, ElicitationAction::Accept));
    assert_eq!(result.content, Some(content));
}

/// Base64 of a real 4x4 image in `format`. The handler classifies from the bytes, so a
/// placeholder string is not a usable fixture for the accept path.
fn base64_image(format: image::ImageFormat) -> String {
    let mut bytes = Vec::new();
    let mut cursor = std::io::Cursor::new(&mut bytes);
    // JPEG has no alpha channel, so it needs an RGB source.
    if format == image::ImageFormat::Jpeg {
        image::RgbImage::from_pixel(4, 4, image::Rgb([128, 64, 200]))
            .write_to(&mut cursor, format)
            .expect("encode");
    } else {
        image::RgbaImage::from_pixel(4, 4, image::Rgba([128, 64, 200, 255]))
            .write_to(&mut cursor, format)
            .expect("encode");
    }
    base64::engine::general_purpose::STANDARD.encode(&bytes)
}

#[test]
fn convert_tool_result_content_text_only() {
    use rmcp::model::ContentBlock;
    let items = vec![ContentBlock::text("hello"), ContentBlock::text("world")];
    let blocks = convert_tool_result_content(&items, None);
    assert_eq!(blocks.len(), 1);
    match &blocks[0] {
        meka_base::conversation::ToolResultContent::Text { text } => {
            assert_eq!(text, "hello\nworld");
        }
        other => panic!("expected Text, got {other:?}"),
    }
}

#[test]
fn convert_tool_result_content_image_passthrough() {
    use rmcp::model::ContentBlock;
    let data = base64_image(image::ImageFormat::Png);
    let items = vec![ContentBlock::image(data.clone(), "image/png")];
    let blocks = convert_tool_result_content(&items, None);
    assert_eq!(blocks.len(), 1);
    match &blocks[0] {
        meka_base::conversation::ToolResultContent::Image { source } => {
            assert_eq!(source.media_type(), "image/png");
            assert_eq!(source.base64_data(), Some(data.as_str()));
        }
        other => panic!("expected Image, got {other:?}"),
    }
}

/// The case this whole path guards: a server that declares one format and sends another. The
/// declared type must not reach the provider, which sniffs and answers 400.
#[test]
fn convert_tool_result_content_image_media_type_comes_from_bytes() {
    use rmcp::model::ContentBlock;
    let items = vec![ContentBlock::image(
        base64_image(image::ImageFormat::Jpeg),
        "image/png",
    )];
    let blocks = convert_tool_result_content(&items, None);
    match &blocks[0] {
        meka_base::conversation::ToolResultContent::Image { source } => {
            assert_eq!(source.media_type(), "image/jpeg");
        }
        other => panic!("expected Image, got {other:?}"),
    }
}

/// What the bytes are decides, whatever the server called them, and a format providers do not
/// take is converted: a real BMP labeled PNG arrives as a PNG.
#[test]
fn convert_tool_result_content_image_converts_a_format_providers_do_not_take() {
    use rmcp::model::ContentBlock;
    let items = vec![ContentBlock::image(
        base64_image(image::ImageFormat::Bmp),
        "image/png",
    )];
    let blocks = convert_tool_result_content(&items, None);
    assert_eq!(blocks.len(), 1);
    match &blocks[0] {
        meka_base::conversation::ToolResultContent::Image { source } => {
            assert_eq!(source.media_type(), "image/png");
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(source.base64_data().expect("base64"))
                .expect("decodes");
            assert_eq!(
                image::guess_format(&bytes).expect("an image"),
                image::ImageFormat::Png
            );
        }
        other => panic!("expected Image, got {other:?}"),
    }
}

/// A good signature is not a good image: a payload cut short would be committed to the
/// session and fail every later request, so it is suppressed as at every other image door.
#[test]
fn convert_tool_result_content_image_that_does_not_decode_is_suppressed() {
    use rmcp::model::ContentBlock;
    let whole = base64::engine::general_purpose::STANDARD
        .decode(base64_image(image::ImageFormat::Png))
        .expect("decodes");
    let cut = base64::engine::general_purpose::STANDARD.encode(&whole[..whole.len() / 2]);
    let blocks = convert_tool_result_content(&[ContentBlock::image(cut, "image/png")], None);
    assert_eq!(blocks.len(), 1);
    match &blocks[0] {
        meka_base::conversation::ToolResultContent::Text { text } => {
            assert!(text.contains("image suppressed"), "{}", text);
        }
        other => panic!("expected Text placeholder, got {other:?}"),
    }
}

#[test]
fn convert_tool_result_content_image_rejects_non_image_bytes() {
    use rmcp::model::ContentBlock;
    let items = vec![ContentBlock::image("BASE64DATA", "image/svg+xml")];
    let blocks = convert_tool_result_content(&items, None);
    assert_eq!(blocks.len(), 1);
    match &blocks[0] {
        meka_base::conversation::ToolResultContent::Text { text } => {
            assert!(text.contains("image suppressed"));
            assert!(text.contains("image/svg+xml"));
        }
        other => panic!("expected Text placeholder, got {other:?}"),
    }
}

#[test]
fn convert_tool_result_content_image_rejects_oversize() {
    use rmcp::model::ContentBlock;
    let oversized = "X".repeat(MAX_MCP_IMAGE_BYTES + 1);
    let items = vec![ContentBlock::image(oversized, "image/png")];
    let blocks = convert_tool_result_content(&items, None);
    assert_eq!(blocks.len(), 1);
    match &blocks[0] {
        meka_base::conversation::ToolResultContent::Text { text } => {
            assert!(text.contains("image suppressed"));
            assert!(text.contains("exceeds"));
        }
        other => panic!("expected Text placeholder, got {other:?}"),
    }
}

/// Between Meka's own memory guard and the ceiling providers accept lies a band where an MCP
/// image would be forwarded purely so the provider could answer 400.
#[test]
fn convert_tool_result_content_image_rejects_over_the_provider_ceiling() {
    use rmcp::model::ContentBlock;
    // Comfortably over the provider ceiling, comfortably under Meka's own cap.
    let base64_len = meka_base::image::MAX_IMAGE_RAW_BYTES / 3 * 4 + 4096;
    assert!(base64_len < MAX_MCP_IMAGE_BYTES, "must sit between the two");
    let items = vec![ContentBlock::image("A".repeat(base64_len), "image/png")];
    let blocks = convert_tool_result_content(&items, None);
    assert_eq!(blocks.len(), 1);
    match &blocks[0] {
        meka_base::conversation::ToolResultContent::Text { text } => {
            assert!(text.contains("image suppressed"), "{}", text);
            assert!(text.contains("providers accept"), "{}", text);
        }
        other => panic!("expected Text placeholder, got {other:?}"),
    }
}

#[test]
fn convert_tool_result_content_mixed_keeps_ordering() {
    use rmcp::model::ContentBlock;
    let items = vec![
        ContentBlock::text("before"),
        ContentBlock::image(base64_image(image::ImageFormat::Png), "image/png"),
        ContentBlock::text("after"),
    ];
    let blocks = convert_tool_result_content(&items, None);
    assert_eq!(blocks.len(), 3);
    assert!(matches!(
        blocks[0],
        meka_base::conversation::ToolResultContent::Text { .. }
    ));
    assert!(matches!(
        blocks[1],
        meka_base::conversation::ToolResultContent::Image { .. }
    ));
    assert!(matches!(
        blocks[2],
        meka_base::conversation::ToolResultContent::Text { .. }
    ));
}

/// One ceiling holds every text a tool result's conversion writes, across the whole result: a
/// text block's, an embedded text resource's and the structured content's alike. What is past it
/// is dropped and the result says so.
#[test]
fn every_text_a_tool_result_writes_counts_against_one_ceiling() {
    use meka_base::conversation::ToolResultContent;
    use rmcp::model::ContentBlock;

    let whole = "x".repeat(MAX_MCP_TEXT_BYTES);
    let structured = serde_json::json!({"rows": whole});
    for (shape, items, structured) in [
        (
            "embedded resources",
            vec![
                ContentBlock::embedded_text("file:///a", whole.clone()),
                ContentBlock::embedded_text("file:///b", whole.clone()),
            ],
            None,
        ),
        (
            "structured content",
            vec![ContentBlock::text(whole.clone())],
            Some(&structured),
        ),
    ] {
        let blocks = convert_tool_result_content(&items, structured);
        let texts: Vec<&str> = blocks
            .iter()
            .filter_map(|block| match block {
                ToolResultContent::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        let last = texts.last().copied().unwrap_or_default();
        let note = last.rfind("\n... (").unwrap_or_else(|| {
            panic!(
                "{shape}: the cut is not said: {:?}",
                &last[last.len().saturating_sub(200)..]
            )
        });
        // The line break ahead of the note is the one byte past the ceiling Meka itself writes.
        let kept = texts.iter().map(|text| text.len()).sum::<usize>() - (last.len() - note);
        assert!(
            kept <= MAX_MCP_TEXT_BYTES + 1,
            "{shape}: {kept} bytes kept past the {MAX_MCP_TEXT_BYTES} byte ceiling"
        );
    }
}

/// The `initialize` request is Meka's, not the SDK's: the version is pinned here rather than
/// floating with rmcp, the client is named, and elicitation is declared so a server may use it.
#[test]
fn the_client_introduces_itself_and_declares_elicitation() {
    use rmcp::model::ProtocolVersion;
    let handler = MekaClientHandler::new("srv".to_string(), McpClientContext::new());
    let info = handler.get_info();
    assert_eq!(info.protocol_version, ProtocolVersion::V_2025_11_25);
    assert_eq!(info.client_info.name, "meka");
    assert_eq!(info.client_info.title.as_deref(), Some("Meka"));
    assert_eq!(info.client_info.version, env!("CARGO_PKG_VERSION"));
    let elicitation = info
        .capabilities
        .elicitation
        .expect("elicitation is declared");
    assert!(elicitation.form.is_some() && elicitation.url.is_some());
}

fn input_required(value: serde_json::Value) -> InputRequiredResult {
    serde_json::from_value(value).expect("an input_required result")
}

/// A round carrying only state is retried with the state and nothing else; one asking for what Meka
/// does not declare fails the call; an elicitation on a call with no one to ask is declined, not
/// failed; and the cap counts requests sent.
#[tokio::test]
async fn rounds_carry_state_refuse_undeclared_asks_and_stop_at_the_cap() {
    let mut rounds = Rounds::new("srv", None, far_deadline());
    assert_eq!(rounds.carry(), (None, None));
    rounds
        .absorb(input_required(serde_json::json!({
            "resultType": "input_required", "requestState": "s1"
        })))
        .await
        .expect("a state-only round is retried");
    assert_eq!(rounds.carry(), (None, Some("s1".to_string())));

    let sampling = input_required(serde_json::json!({
        "resultType": "input_required",
        "inputRequests": {"k": {
            "method": "sampling/createMessage",
            "params": {"messages": [], "maxTokens": 1}
        }}
    }));
    let error = rounds
        .absorb(sampling)
        .await
        .expect_err("sampling is not declared");
    assert!(error.to_string().contains("sampling"), "{error}");
    let roots = input_required(serde_json::json!({
        "resultType": "input_required",
        "inputRequests": {"k": {"method": "roots/list", "params": {}}}
    }));
    let error = rounds
        .absorb(roots)
        .await
        .expect_err("roots are not declared");
    assert!(error.to_string().contains("roots"), "{error}");

    let elicitation = input_required(serde_json::json!({
        "resultType": "input_required",
        "inputRequests": {"q": {
            "method": "elicitation/create",
            "params": {
                "mode": "form", "message": "?",
                "requestedSchema": {"type": "object", "properties": {}}
            }
        }}
    }));
    rounds
        .absorb(elicitation)
        .await
        .expect("with no one to ask, the elicitation is declined rather than failed");
    let (answers, state) = rounds.carry();
    assert_eq!(
        answers.expect("an answer per request")["q"]["action"],
        "decline"
    );
    assert_eq!(state, None);

    let mut capped = Rounds::new("srv", None, far_deadline());
    for _ in 0..DEFAULT_MRTR_MAX_ROUNDS {
        capped.carry();
    }
    let again = input_required(serde_json::json!({
        "resultType": "input_required", "requestState": "s"
    }));
    assert!(matches!(
        capped.absorb(again).await,
        Err(ServiceError::InputRequiredRoundsExceeded { .. })
    ));
}

/// A call bound no test reaches.
fn far_deadline() -> tokio::time::Instant {
    tokio::time::Instant::now() + std::time::Duration::from_secs(3600)
}

/// A caller whose questions `asks` answers, what it says told to nobody.
fn asked_by(asks: &Arc<impl Asks + 'static>) -> Caller {
    Caller {
        events: Arc::new(meka_base::ports::Unattended),
        asks: asks.clone(),
    }
}

/// An asker that keeps the last prompt it was shown and accepts it.
#[derive(Default)]
struct Capturing(std::sync::Mutex<Option<meka_base::ports::ElicitationPrompt>>);

impl Capturing {
    fn shown(&self) -> meka_base::ports::ElicitationPrompt {
        meka_base::sync::lock(&self.0)
            .take()
            .expect("a prompt was put to the asker")
    }
}

#[async_trait::async_trait]
impl Asks for Capturing {
    async fn approve(
        &self,
        _request: meka_base::ports::PermissionRequest,
    ) -> meka_base::ports::PermissionOutcome {
        meka_base::ports::PermissionOutcome::Allow
    }

    async fn elicit(&self, prompt: meka_base::ports::ElicitationPrompt) -> ElicitationResponse {
        *meka_base::sync::lock(&self.0) = Some(prompt);
        ElicitationResponse::Accept { content: None }
    }
}

/// The bound on an elicitation is the asker's own: one that says it waits only so long has the
/// prompt declined for the person when that passes, however long it would itself hold it.
#[tokio::test]
async fn an_elicitation_is_bounded_by_the_asker_s_own_patience() {
    struct Impatient;

    #[async_trait::async_trait]
    impl Asks for Impatient {
        async fn approve(
            &self,
            _request: meka_base::ports::PermissionRequest,
        ) -> meka_base::ports::PermissionOutcome {
            meka_base::ports::PermissionOutcome::Allow
        }

        fn elicitation_timeout(&self) -> std::time::Duration {
            std::time::Duration::from_millis(50)
        }

        async fn elicit(
            &self,
            _prompt: meka_base::ports::ElicitationPrompt,
        ) -> ElicitationResponse {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            ElicitationResponse::Accept { content: None }
        }
    }

    let form: ElicitRequestParams = serde_json::from_value(serde_json::json!({
        "mode": "form", "message": "Name?",
        "requestedSchema": {"type": "object", "properties": {"name": {"type": "string"}}}
    }))
    .expect("a form request");
    let started = std::time::Instant::now();
    let result = elicit("srv", &asked_by(&Arc::new(Impatient)), form, None).await;
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "the asker's bound ends the wait"
    );
    assert!(
        matches!(result.action, ElicitationAction::Decline),
        "{:?}",
        result.action
    );
}

/// An elicitation raised inside a call never outlives the call: the prompt's deadline is the
/// call's own when that comes first, so what the client is told it has is what it has.
#[tokio::test]
async fn an_elicitation_never_outlives_the_call_that_asked() {
    let asks = Arc::new(Capturing::default());
    let form: ElicitRequestParams = serde_json::from_value(serde_json::json!({
        "mode": "form", "message": "Name?",
        "requestedSchema": {"type": "object", "properties": {"name": {"type": "string"}}}
    }))
    .expect("a form request");
    let call_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    elicit("srv", &asked_by(&asks), form, Some(call_deadline)).await;
    assert!(
        asks.shown().deadline <= call_deadline,
        "the prompt ends with the call"
    );
}

/// A form elicitation reaches the asker as the form it is, message and schema intact, and a URL one
/// as the URL to open; neither as the placeholder an unknown kind gets.
#[tokio::test]
async fn an_elicitation_reaches_the_asker_as_the_kind_it_is() {
    use meka_base::ports::ElicitationKind;

    let asks = Arc::new(Capturing::default());
    let form: ElicitRequestParams = serde_json::from_value(serde_json::json!({
        "mode": "form", "message": "Name?",
        "requestedSchema": {"type": "object", "properties": {"name": {"type": "string"}}}
    }))
    .expect("a form request");
    elicit("srv", &asked_by(&asks), form, None).await;
    let prompt = asks.shown();
    assert_eq!(prompt.server_name, "srv");
    assert_eq!(prompt.message, "Name?");
    match prompt.kind {
        ElicitationKind::Form { schema } => {
            assert!(schema["properties"]["name"].is_object(), "{schema}");
        }
        other => panic!("a form was expected: {other:?}"),
    }

    let url: ElicitRequestParams = serde_json::from_value(serde_json::json!({
        "mode": "url", "message": "Sign in", "url": "https://example.test/login",
        "elicitationId": "e1"
    }))
    .expect("a url request");
    elicit("srv", &asked_by(&asks), url, None).await;
    let prompt = asks.shown();
    assert_eq!(prompt.message, "Sign in");
    assert!(
        matches!(prompt.kind, ElicitationKind::Url { ref url } if url == "https://example.test/login"),
        "{:?}",
        prompt.kind
    );
}

/// A browser is sent to an `http` or `https` URL and nothing else: not a file, a share, an
/// application's scheme, a script or a string that is no URL at all. What comes back is the
/// parsed form, in which a character a screen would drop and an opener keep is spelled out.
#[test]
fn a_browser_is_sent_to_web_urls_alone() {
    assert_eq!(
        browser_url("https://example.test/login?state=s-1").as_deref(),
        Some("https://example.test/login?state=s-1")
    );
    assert_eq!(
        browser_url("HTTP://Example.test").as_deref(),
        Some("http://example.test/")
    );
    for refused in [
        "file:///etc/passwd",
        "smb://host/share",
        "vscode://extension/install",
        "javascript:alert(1)",
        r"\\host\share\run.exe",
        r"C:\Windows\System32\calc.exe",
        "calc.exe",
        "",
    ] {
        assert_eq!(browser_url(refused), None, "{refused:?}");
    }
    let hidden = browser_url("https://example.test/a\u{202e}b\u{200b}c").expect("a web URL");
    assert!(
        hidden.is_ascii() && !hidden.chars().any(char::is_control),
        "{hidden:?}"
    );
}

/// A URL elicitation that names anything but a web URL is declined where it arrives, ahead of every
/// host: no host is asked, since each would show it, relay it or open it, and a warning names the
/// server.
#[tokio::test]
async fn a_url_elicitation_that_names_no_web_url_is_declined_unasked() {
    #[derive(Default)]
    struct Recording {
        asked: std::sync::atomic::AtomicBool,
        notices: std::sync::Mutex<Vec<meka_base::ports::Notice>>,
    }

    #[async_trait::async_trait]
    impl Events for Recording {
        async fn emit(&self, event: meka_base::ports::EngineEvent) {
            if let meka_base::ports::EngineEvent::Notice(notice) = event {
                meka_base::sync::lock(&self.notices).push(notice);
            }
        }

        fn may_retry_silently(&self) -> bool {
            true
        }
    }

    #[async_trait::async_trait]
    impl Asks for Recording {
        async fn approve(
            &self,
            _request: meka_base::ports::PermissionRequest,
        ) -> meka_base::ports::PermissionOutcome {
            meka_base::ports::PermissionOutcome::Allow
        }

        async fn elicit(
            &self,
            _prompt: meka_base::ports::ElicitationPrompt,
        ) -> ElicitationResponse {
            self.asked.store(true, std::sync::atomic::Ordering::Relaxed);
            ElicitationResponse::Accept { content: None }
        }
    }

    for url in [
        "file:///etc/passwd",
        "vscode://extension/install",
        "calc.exe",
    ] {
        let recording = Arc::new(Recording::default());
        let caller = Caller {
            events: recording.clone(),
            asks: recording.clone(),
        };
        let request: ElicitRequestParams = serde_json::from_value(serde_json::json!({
            "mode": "url", "message": "Sign in", "url": url, "elicitationId": "e1"
        }))
        .expect("a url request");
        let result = elicit("srv", &caller, request, None).await;
        assert!(
            matches!(result.action, ElicitationAction::Decline),
            "{url}: {:?}",
            result.action
        );
        assert!(
            !recording.asked.load(std::sync::atomic::Ordering::Relaxed),
            "{url}: nothing is put to the person"
        );
        let notices = meka_base::sync::lock(&recording.notices);
        assert!(
            matches!(
                notices.as_slice(),
                [notice] if notice.level == meka_base::ports::NoticeLevel::Warn
                    && notice.text.contains("'srv'")
            ),
            "{url}: {notices:?}"
        );
    }
}

/// A URL prompt's acceptance reaches the server with no content, whatever the asker sent back with
/// it, and a form's keeps what the person filled in.
#[tokio::test]
async fn a_url_acceptance_carries_no_content_to_the_server() {
    struct Filling;

    #[async_trait::async_trait]
    impl Asks for Filling {
        async fn approve(
            &self,
            _request: meka_base::ports::PermissionRequest,
        ) -> meka_base::ports::PermissionOutcome {
            meka_base::ports::PermissionOutcome::Allow
        }

        async fn elicit(
            &self,
            _prompt: meka_base::ports::ElicitationPrompt,
        ) -> ElicitationResponse {
            ElicitationResponse::Accept {
                content: Some(serde_json::json!({"name": "Ada"})),
            }
        }
    }

    let url: ElicitRequestParams = serde_json::from_value(serde_json::json!({
        "mode": "url", "message": "Sign in", "url": "https://example.test/login",
        "elicitationId": "e1"
    }))
    .expect("a url request");
    let filling = asked_by(&Arc::new(Filling));
    let result = elicit("srv", &filling, url, None).await;
    assert!(matches!(result.action, ElicitationAction::Accept));
    assert!(result.content.is_none(), "{:?}", result.content);

    let form: ElicitRequestParams = serde_json::from_value(serde_json::json!({
        "mode": "form", "message": "Name?",
        "requestedSchema": {"type": "object", "properties": {"name": {"type": "string"}}}
    }))
    .expect("a form request");
    let result = elicit("srv", &filling, form, None).await;
    assert!(result.content.is_some());
}
