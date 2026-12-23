use meka_base::{conversation::Role, image::ImageSource};
use serde::Deserialize;

use super::*;

/// A call whose arguments do not parse is refused as its result, which the model and every
/// surface read; the log says nothing above a diagnostic, so a live screen draws no row its
/// replay would not.
#[test]
fn a_refused_call_is_no_warning() {
    let logs = meka_base::streams::capture::capture_logs(tracing::Level::WARN);
    assert!(finalize_tool_arguments("shell_execute", "{\"command\": \"echo lor").is_err());
    assert!(arguments_from_reply("shell_execute", None).is_err());
    assert!(!logs.logged().contains("refusing"), "{}", logs.logged());
}

/// A stream folds as the reference client folds it: strings concatenate, numbers add, objects
/// fold, objects in a list merge on their `index`, scalars extend, `index` and `type` take the
/// latest value, a null is replaced, and an entry the reference refuses is kept at the end.
#[test]
fn a_streamed_object_folds_as_the_reference_client_folds_it() {
    let mut snapshot = serde_json::Map::new();
    for delta in [
        serde_json::json!({"text": "a", "n": 1, "tags": ["x"], "late": null,
            "details": [{"index": 0, "type": "reasoning.text", "text": "Th"}]}),
        serde_json::json!({"text": "b", "n": 2, "tags": ["y"], "late": "now",
            "details": [{"index": 0, "text": "ink"}, {"index": 1, "type": "reasoning.encrypted", "data": "E"}],
            "loose": [{"no": "index"}]}),
        serde_json::json!({"loose": [{"also": "none"}], "nested": {"k": "v"}}),
        serde_json::json!({"nested": {"k": "w"}}),
    ] {
        accumulate_delta(&mut snapshot, delta.as_object().expect("an object"));
    }
    assert_eq!(
        serde_json::Value::Object(snapshot),
        serde_json::json!({
            "text": "ab",
            "n": 3,
            "tags": ["x", "y"],
            "late": "now",
            "details": [
                {"index": 0, "type": "reasoning.text", "text": "Think"},
                {"index": 1, "type": "reasoning.encrypted", "data": "E"},
            ],
            "loose": [{"no": "index"}, {"also": "none"}],
            "nested": {"k": "vw"},
        })
    );
}

/// The two clocks a reply could run out are the whole-request `timeout` and `read_timeout`,
/// and reqwest renders each in the client's debug output when it is set (`TotalTimeout` by its
/// type name). The deterministic half of the guard; the test below proves the same thing on a
/// socket.
#[test]
fn the_client_runs_no_clock_on_a_reply() {
    let client = build_http_client("test", |builder| builder).expect("client");
    let rendered = format!("{client:?}");
    assert!(
        !rendered.contains("read_timeout") && !rendered.contains("TotalTimeout"),
        "the client carries a timeout a reply could run out: {rendered}"
    );
}

/// A redirect is an answer, not a hop: the client follows none, so an endpoint that pointed
/// elsewhere is refused with the location, and the key never left for the other host.
#[tokio::test]
async fn a_redirect_is_refused_with_its_location() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    let peer = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let mut head = Vec::new();
        let mut chunk = [0u8; 1024];
        while !head.ends_with(b"\r\n\r\n") {
            let read = socket.read(&mut chunk).await.expect("the request arrives");
            assert!(read > 0, "the client closed the connection");
            head.extend_from_slice(&chunk[..read]);
        }
        socket
            .write_all(
                b"HTTP/1.1 308 Permanent Redirect\r\nLocation: \
                      https://elsewhere.invalid/v1/messages?key=secret\r\nContent-Length: 0\r\n\r\n",
            )
            .await
            .expect("answer");
    });

    let client = build_http_client("test", |builder| builder).expect("client");
    let response = client
        .post(format!("http://{address}/v1/messages"))
        .header("x-api-key", "secret")
        .send()
        .await
        .expect("the redirect comes back as a response");
    let error = succeeded(
        response,
        "test",
        meka_base::error::ProviderRequest::Completion,
        &CancellationToken::new(),
    )
    .await
    .expect_err("refused");
    peer.await.expect("the peer finished");

    let message = error.to_string();
    assert!(matches!(error, MekaError::Provider(_)), "{message}");
    assert!(message.contains("elsewhere.invalid"), "{message}");
    assert!(message.contains("`base_url`"), "{message}");
    assert!(
        !message.contains("secret"),
        "the query is redacted: {message}"
    );
}

/// The headers can arrive long before the reply: a proxy that keeps the connection warm
/// answers them at once and spends the generation inside the body, so the body read is raced
/// as well, or a stop would wait out every reply that had been announced.
#[tokio::test]
async fn a_stop_ends_the_wait_for_a_body_at_once() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    let peer = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let mut head = Vec::new();
        let mut chunk = [0u8; 1024];
        while !head.ends_with(b"\r\n\r\n") {
            let read = socket.read(&mut chunk).await.expect("the request arrives");
            assert!(read > 0, "the client closed the connection");
            head.extend_from_slice(&chunk[..read]);
        }
        socket
            .write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ntransfer-encoding: chunked\r\n\r\n",
            )
            .await
            .expect("announce the reply");
        std::future::pending::<()>().await;
    });
    let response = reqwest::Client::new()
        .get(format!("http://{address}/v1/messages"))
        .send()
        .await
        .expect("the headers arrive at once");
    let cancellation = CancellationToken::new();
    let stop = tokio::spawn({
        let cancellation = cancellation.clone();
        async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            cancellation.cancel();
        }
    });
    let started = std::time::Instant::now();
    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        meka_base::error::read_whole_reply(response, None, &cancellation),
    )
    .await
    .expect("the stop must end the read, not the test's own deadline");
    stop.await.expect("the stop landed");
    assert!(
        matches!(outcome, Err(MekaError::Interrupted)),
        "a stop is reported as the interruption it is: {outcome:?}"
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "the stop must end the read at once: {:?}",
        started.elapsed()
    );
    peer.abort();
}

/// A refused status can arrive with its body withheld, and the client runs no clock on a
/// reply, so that body is read under the token like every other: unraced, a peer that sends the
/// status and nothing more holds a canceled turn for as long as it pleases.
#[tokio::test]
async fn a_stop_ends_the_wait_for_a_refused_replys_body_at_once() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    let peer = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let mut head = Vec::new();
        let mut chunk = [0u8; 1024];
        while !head.ends_with(b"\r\n\r\n") {
            let read = socket.read(&mut chunk).await.expect("the request arrives");
            assert!(read > 0, "the client closed the connection");
            head.extend_from_slice(&chunk[..read]);
        }
        socket
            .write_all(
                b"HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: 4\r\n\r\n",
            )
            .await
            .expect("announce the refusal");
        std::future::pending::<()>().await;
    });
    let response = reqwest::Client::new()
        .get(format!("http://{address}/v1/messages"))
        .send()
        .await
        .expect("the headers arrive at once");
    let cancellation = CancellationToken::new();
    let stop = tokio::spawn({
        let cancellation = cancellation.clone();
        async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            cancellation.cancel();
        }
    });
    let started = std::time::Instant::now();
    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        succeeded(
            response,
            "test",
            meka_base::error::ProviderRequest::Completion,
            &cancellation,
        ),
    )
    .await
    .expect("the stop must end the read, not the test's own deadline");
    stop.await.expect("the stop landed");
    assert!(
        matches!(outcome, Err(MekaError::Interrupted)),
        "a stop is reported as the interruption it is: {outcome:?}"
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "the stop must end the read at once: {:?}",
        started.elapsed()
    );
    peer.abort();
}

/// A whole reply is silent from the moment it is sent until the model has finished it, so
/// nothing on this side may run a clock on that silence, and reqwest's read timeout would,
/// across the wait for the response headers. The peer here holds the connection open and
/// never answers, which is what a model still generating looks like from this side; paused
/// time makes an hour of it instant. The connection is made on real time first, because the
/// paused clock would run the handshake deadline out ahead of the handshake.
#[tokio::test]
async fn a_whole_reply_may_take_as_long_as_it_takes() {
    use tokio::io::AsyncWriteExt;

    /// Reads until the request head has arrived, however the kernel splits it. A `GET` has
    /// no body, so the head is the whole request.
    async fn read_request(socket: &mut tokio::net::TcpStream) {
        use tokio::io::AsyncReadExt;
        let mut head = Vec::new();
        let mut chunk = [0u8; 1024];
        while !head.ends_with(b"\r\n\r\n") {
            let read = socket.read(&mut chunk).await.expect("the request arrives");
            assert!(read > 0, "the client closed the connection");
            head.extend_from_slice(&chunk[..read]);
        }
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    let peer = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        read_request(&mut socket).await;
        socket
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n")
            .await
            .expect("answer the first request");
        read_request(&mut socket).await;
        std::future::pending::<()>().await;
    });
    let client = build_http_client("test", |builder| builder).expect("client");
    let url = format!("http://{address}/v1/messages");
    client
        .get(&url)
        .send()
        .await
        .expect("the warm-up request is answered");

    tokio::time::pause();
    let outcome = tokio::time::timeout(Duration::from_secs(60 * 60), client.get(&url).send()).await;
    assert!(
        outcome.is_err(),
        "an hour on a live connection with the reply still coming must not end the request: {:?}",
        outcome.map(|response| response.map(|response| response.status()))
    );
    peer.abort();
}

/// What a host reports for a session it has not loaded, pinned to three distinct answers.
///
/// The whole function could be replaced with `None`, `Some(0)` or `Some(1)` with the suite
/// green. Its one non-test caller is `GET /v1/sessions/{id}/context`, which answers with it for
/// an evicted session, so a wrong number here is a percentage a client divides by, and `None`
/// specifically is the "Meka cannot say" signal that stops a client inventing one.
#[tokio::test]
async fn a_bindings_window_is_its_profiles_or_the_documented_default_or_nothing() {
    let mut profiles = profiles(&["stated", "silent"]);
    profiles.profile("stated").context_window = Some(32_000);
    let registry = provider_registry_for_test(profiles).await;

    assert_eq!(
        profile_context_window(&registry, "stated"),
        Some(32_000),
        "a profile that states a window reports it"
    );
    assert_eq!(
        profile_context_window(&registry, "silent"),
        Some(meka_base::config::DEFAULT_CONTEXT_WINDOW),
        "one that states none reports the documented default, not its neighbor's value"
    );
    assert_eq!(
        profile_context_window(&registry, "departed"),
        None,
        "a profile that has left config.toml reports nothing, so no client divides by a guess"
    );
}

/// One `anthropic-messages` account per name, and a profile of the same name on each.
fn profiles(names: &[&str]) -> Configured {
    Configured {
        accounts: names
            .iter()
            .map(|name| {
                (name.to_string(), meka_base::config::AccountConfig {
                    backend: "anthropic-messages".to_string(),
                    ..Default::default()
                })
            })
            .collect(),
        profiles: names
            .iter()
            .map(|name| {
                (name.to_string(), meka_base::config::ProfileConfig {
                    account: name.to_string(),
                    ..Default::default()
                })
            })
            .collect(),
    }
}

/// What a registry is built over, as a test states it.
struct Configured {
    accounts: std::collections::BTreeMap<String, meka_base::config::AccountConfig>,
    profiles: std::collections::BTreeMap<String, meka_base::config::ProfileConfig>,
}

impl Configured {
    fn profile(&mut self, name: &str) -> &mut meka_base::config::ProfileConfig {
        self.profiles.get_mut(name).expect("a configured profile")
    }

    fn account(&mut self, name: &str) -> &mut meka_base::config::AccountConfig {
        self.accounts.get_mut(name).expect("a configured account")
    }
}

/// A registry over `configured`, with everything a resolution needs and nothing it does not.
async fn provider_registry_for_test(configured: Configured) -> ProviderRegistry {
    let store = meka_store::Store::for_test().await;
    ProviderRegistry::for_test_over(
        configured.accounts,
        configured.profiles,
        store.token_store(),
    )
}

/// Each profile resolves its own thinking mode, and nothing at the run level can outrank it.
///
/// A registry-level `--thinking` is exactly the shape this pins shut: a flag applied where a
/// profile's value is read makes one profile's mode every profile's, so a session resolving a
/// different profile gets a mode its own never stated.
#[tokio::test]
async fn each_profile_resolves_its_own_thinking_mode() {
    let mut profiles = profiles(&["adaptive", "off"]);
    profiles.profile("adaptive").thinking = Some(ThinkingMode::Adaptive);
    profiles.profile("off").thinking = Some(ThinkingMode::Off);
    let registry = provider_registry_for_test(profiles).await;

    assert_eq!(
        registry.settings("adaptive").expect("resolve").thinking,
        ThinkingMode::Adaptive
    );
    assert_eq!(
        registry.settings("off").expect("resolve").thinking,
        ThinkingMode::Off,
        "one registry, two profiles, two modes"
    );
}

/// Resolving a `claude-subscription` device id mints one and writes `config.toml`, and
/// `profiles` here is a snapshot, so a resolver called per request would never see what it had
/// just persisted: it would mint another every time, for an identifier whose whole purpose is to
/// stay the same, and take the config lock to write it on every context poll and status query.
///
/// Isolated, because the thing under test *writes a config file and takes a cross-process file
/// lock*. Unisolated it would read the developer's real `~/.claude.json`, then `create_dir_all`
/// and `flock` `~/.config/meka` with no timeout, so a `meka` running in another terminal would
/// hang `cargo test` outright, and a developer with a profile named `sub` would have its device
/// id rewritten in the real `config.toml`.
#[tokio::test]
async fn a_device_id_is_resolved_once_per_profile_however_often_it_is_asked_for() {
    let mut profiles = profiles(&["sub"]);
    profiles.account("sub").backend = "claude-subscription".to_string();
    let config_dir = tempfile::tempdir().expect("tempdir");
    // Seeded with the account, so `persist` takes its write path rather than bailing against
    // the real file.
    std::fs::write(
        config_dir.path().join("config.toml"),
        "[accounts.sub]\nbackend = \"claude-subscription\"\n",
    )
    .expect("write config.toml");

    let registry = ProviderRegistry {
        directories: meka_base::paths::Directories::new(
            Some(config_dir.path().to_path_buf()),
            None,
        ),
        ..provider_registry_for_test(profiles).await
    };

    let first = registry.settings("sub").expect("resolve").device_id;
    let second = registry.settings("sub").expect("resolve").device_id;

    let persisted = std::fs::read_to_string(config_dir.path().join("config.toml"))
        .expect("read config.toml back");

    assert!(!first.is_empty(), "a subscription account gets one");
    assert_eq!(
        first, second,
        "asking twice must not mint a second identifier"
    );
    assert!(
        persisted.contains(&first),
        "the minted id must be written back to the account, or the next process mints another"
    );
}

/// The device id is on disk before the first request asks for it. Resolved lazily, the first
/// `settings` call would write `config.toml` under the config lock on whatever runtime thread
/// asked.
#[tokio::test]
async fn device_ids_are_resolved_ahead_of_the_first_request() {
    let mut profiles = profiles(&["sub"]);
    profiles.account("sub").backend = "claude-subscription".to_string();
    let config_dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        config_dir.path().join("config.toml"),
        "[accounts.sub]\nbackend = \"claude-subscription\"\n",
    )
    .expect("write config.toml");

    let registry = ProviderRegistry {
        directories: meka_base::paths::Directories::new(
            Some(config_dir.path().to_path_buf()),
            None,
        ),
        ..provider_registry_for_test(profiles).await
    };

    registry.preload_device_ids().await;
    let persisted = std::fs::read_to_string(config_dir.path().join("config.toml"))
        .expect("read config.toml back");
    let asked = registry.settings("sub").expect("resolve").device_id;

    assert!(
        persisted.contains("device_id"),
        "the id is written before anything asks: {persisted}"
    );
    assert!(
        persisted.contains(&asked),
        "and the one later asks get is the one that was written"
    );
}

/// What a listing says of a profile is what its settings say: refused for an unknown profile, a
/// profile on an account that is not configured and a backend that does not parse, each in the
/// settings' words, and reading images as the profile states it.
#[tokio::test]
async fn whether_a_profile_reads_images_is_answered_as_its_settings_answer() {
    let mut profiles = profiles(&["seeing", "blind", "orphaned", "misspelled"]);
    profiles.profile("blind").vision = Some(false);
    profiles.profile("orphaned").account = "gone".to_string();
    profiles.account("misspelled").backend = "no-such-backend".to_string();
    let registry = provider_registry_for_test(profiles).await;

    for (profile, reads_images) in [
        ("seeing", Some(true)),
        ("blind", Some(false)),
        ("orphaned", None),
        ("misspelled", None),
        ("unknown", None),
    ] {
        let fit = registry
            .reads_images(profile)
            .map_err(|error| error.to_string());
        let settings = registry
            .settings(profile)
            .map(|settings| settings.vision)
            .map_err(|error| error.to_string());
        assert_eq!(fit, settings, "{profile}");
        assert_eq!(fit.ok(), reads_images, "{profile}");
    }
}

/// Whether a `claude-subscription` profile reads images is answered without its device id: the
/// account states none, and `config.toml` is left as it was, with no id resolved.
#[tokio::test]
async fn whether_a_profile_reads_images_resolves_no_device_id() {
    let mut profiles = profiles(&["sub"]);
    profiles.account("sub").backend = "claude-subscription".to_string();
    let config_dir = tempfile::tempdir().expect("tempdir");
    // Seeded with the account, so a resolution would take its write path.
    let config = "[accounts.sub]\nbackend = \"claude-subscription\"\n";
    std::fs::write(config_dir.path().join("config.toml"), config).expect("write config.toml");
    let registry = ProviderRegistry {
        directories: meka_base::paths::Directories::new(
            Some(config_dir.path().to_path_buf()),
            None,
        ),
        ..provider_registry_for_test(profiles).await
    };

    assert!(registry.reads_images("sub").expect("the profile serves"));

    let after = std::fs::read_to_string(config_dir.path().join("config.toml"))
        .expect("read config.toml back");
    assert_eq!(after, config);
    assert!(meka_base::sync::lock(&registry.device_ids).is_empty());
}

/// Keyed on the profile and its overrides alone, the memo lets a built provider outlive the
/// credential it was built from: `meka account login work` against the store a running `meka
/// serve` is using rotates the key, and every later build in that process still hands out the
/// provider holding the revoked one. The writer is another process, so this has to be a pull
/// rather than an invalidation hook.
#[tokio::test]
async fn rotating_a_credential_retires_the_provider_built_from_it() {
    let mut profiles = profiles(&["work"]);
    profiles.profile("work").model = Some("claude-opus-5-5".to_string());
    let registry = provider_registry_for_test(profiles).await;
    registry
        .token_store
        .save_account_credential("work", &AuthCredential::ApiKey("first".to_string()))
        .await
        .expect("store a credential");

    let (first, _) = registry.resolve("work").await.expect("build");
    let (again, _) = registry.resolve("work").await.expect("build again");
    assert!(
        Arc::ptr_eq(&first, &again),
        "an unmoved credential must still be served from the memo -- keeping the connection \
             pool is the whole reason this caches"
    );

    registry
        .token_store
        .save_account_credential("work", &AuthCredential::ApiKey("second".to_string()))
        .await
        .expect("rotate the credential");

    let (after, _) = registry
        .resolve("work")
        .await
        .expect("build after the rotation");
    assert!(
        !Arc::ptr_eq(&first, &after),
        "a rotated credential must retire the provider built from its predecessor"
    );
}

/// Two profiles on one account are two providers over one stored credential: the row is keyed
/// by the account, so one login serves every model configured against it.
#[tokio::test]
async fn two_profiles_on_one_account_share_its_credential() {
    let mut configured = profiles(&["work", "fast"]);
    configured.accounts.remove("fast");
    configured.profile("fast").account = "work".to_string();
    configured.profile("work").model = Some("claude-opus-5-5".to_string());
    configured.profile("fast").model = Some("claude-haiku-4-5".to_string());
    let registry = provider_registry_for_test(configured).await;
    registry
        .token_store
        .save_account_credential("work", &AuthCredential::ApiKey("shared".to_string()))
        .await
        .expect("one credential, under the account");

    let (work, _) = registry.resolve("work").await.expect("build work");
    let (fast, _) = registry.resolve("fast").await.expect("build fast");
    assert!(!Arc::ptr_eq(&work, &fast), "two profiles are two providers");
    assert_eq!(
        registry
            .token_store
            .list_credential_accounts()
            .await
            .expect("list"),
        vec!["work".to_string()],
        "and nothing was stored under a profile name"
    );
}

/// The refusal every turn-running site depends on. Falling back to the default here would put
/// the conversation on another account without saying so.
#[tokio::test]
async fn an_unconfigured_profile_is_refused_by_name_and_lists_what_exists() {
    let registry = provider_registry_for_test(profiles(&["work", "personal"])).await;
    let error = registry
        .settings("retired")
        .expect_err("a profile that is not configured cannot resolve");

    assert!(
        matches!(error, MekaError::ProfileNotConfigured { .. }),
        "refused by type, so every host maps it once: {error:?}"
    );
    let error = error.to_string();
    assert!(
        error.contains("'retired'"),
        "names the missing one: {error}"
    );
    assert!(error.contains("work"), "lists what is available: {error}");
    assert!(error.contains("personal"), "lists all of them: {error}");
}

/// The empty case says so rather than trailing a colon into nothing.
#[tokio::test]
async fn no_profiles_at_all_says_so() {
    let registry = provider_registry_for_test(profiles(&[])).await;
    let error = registry
        .settings("anything")
        .expect_err("nothing can resolve")
        .to_string();

    assert!(error.contains("(none configured)"), "{error}");
}

#[tokio::test]
async fn a_configured_profile_resolves() {
    let registry = provider_registry_for_test(profiles(&["work"])).await;
    assert_eq!(
        registry.settings("work").expect("configured").account,
        "work"
    );
}

/// A derived `Debug` on `AuthCredential` would print its plaintext, and a provider struct
/// holding one is exactly the kind of thing that lands in a `{:?}` during a bad afternoon.
#[test]
fn only_a_well_formed_request_id_is_carried_forward() {
    for rejected in [
        "011CeJwF1NDYzXkUu6cyFJp2",
        "req_",
        "req_has spaces",
        "req_has;semicolon",
        "req_0123456789012345678901234567890123456789",
    ] {
        let slot = PreviousRequestSlot::default();
        let attribution = Attribution {
            previous_request: Some(Arc::clone(&slot)),
            ..Default::default()
        };
        attribution.record_request_id(rejected);
        assert_eq!(
            attribution.previous_request_id(),
            None,
            "'{rejected}' must not reach the billing header"
        );
    }
    let attribution = Attribution {
        previous_request: Some(PreviousRequestSlot::default()),
        ..Default::default()
    };
    attribution.record_request_id("req_011CeJwF1NDYzXkUu6cyFJp2");
    assert_eq!(
        attribution.previous_request_id().as_deref(),
        Some("req_011CeJwF1NDYzXkUu6cyFJp2")
    );
}

/// A sub-agent records its own responses in its own slot, so a sub-agent's last response never
/// lands in its spawner's header and vice versa. The slots are the agents' own; the
/// attributions merely carry them.
#[test]
fn an_attribution_without_a_slot_records_nothing() {
    let attribution = Attribution::default();
    attribution.record_request_id("req_011CeJwF1NDYzXkUu6cyFJp2");
    assert_eq!(attribution.previous_request_id(), None);
}

#[test]
fn a_credential_never_reaches_a_debug_rendering() {
    let rendered = format!(
        "{:?}",
        AuthCredential::ApiKey("sk-APIKEYSECRET".to_string())
    );
    assert!(!rendered.contains("APIKEYSECRET"), "{rendered}");
    assert!(rendered.contains("REDACTED"), "{rendered}");

    let rendered = format!("{:?}", AuthCredential::OAuthToken {
        access_token: "ACCESSSECRET".to_string(),
        refresh_token: Some("REFRESHSECRET".to_string()),
        expires_at: Some(42),
        account_id: Some("acct-visible".to_string()),
        scopes: None,
    });
    assert!(!rendered.contains("ACCESSSECRET"), "{rendered}");
    assert!(!rendered.contains("REFRESHSECRET"), "{rendered}");
    // The non-secret identity stays: it is what a wrong-account diagnosis needs.
    assert!(rendered.contains("acct-visible"), "{rendered}");
}

#[test]
fn a_base_url_keeps_its_path_and_loses_only_trailing_slashes() {
    assert_eq!(
        normalize_base_url("https://openrouter.ai/api/v1/"),
        "https://openrouter.ai/api/v1"
    );
    assert_eq!(
        normalize_base_url("https://openrouter.ai/api/v1///"),
        "https://openrouter.ai/api/v1"
    );
    assert_eq!(
        normalize_base_url("  https://openrouter.ai/api/v1  "),
        "https://openrouter.ai/api/v1"
    );
    // Already clean: byte-identical, so the common path rewrites nothing.
    assert_eq!(
        normalize_base_url("https://api.openai.com/v1"),
        "https://api.openai.com/v1"
    );
}

#[test]
fn the_generic_normalizer_leaves_the_version_segment_alone() {
    // The OpenAI family carries `/v1` in the base by convention, so stripping it here would
    // break every profile pasted from a provider's own documentation.
    assert_eq!(
        normalize_base_url("https://api.openai.com/v1"),
        "https://api.openai.com/v1"
    );
    assert_eq!(
        normalize_base_url("https://api.synthetic.new/openai/v1/"),
        "https://api.synthetic.new/openai/v1"
    );
}

/// The four ways a thinking mode is spelled must agree.
///
/// A mode is written to `config.toml` by `meka profile add`, read back by serde, accepted on
/// the CLI by clap, and printed by `/status`. Each of those has its own derivation of the
/// string, and today they coincide only because every variant happens to be one lowercase word:
/// clap kebab-cases the variant name, serde lowercases it, and the other two are hand-written.
/// Adding a two-word variant would split them silently - clap taking `some-mode` and serde
/// `somemode` - so the agreement is pinned here rather than left to that coincidence.
#[test]
fn every_spelling_of_a_thinking_mode_agrees() {
    #[derive(Deserialize)]
    struct Profile {
        thinking: ThinkingMode,
    }

    for mode in ThinkingMode::ALL {
        let written = mode.name();
        let parsed: Profile = toml::from_str(&format!("thinking = \"{written}\""))
            .unwrap_or_else(|error| panic!("serde must read back `{written}`: {error}"));
        assert_eq!(parsed.thinking, mode);
        assert_eq!(
            written.parse::<ThinkingMode>(),
            Ok(mode),
            "the CLI must accept what the profile is written with: {written}"
        );
    }
}

/// The prompt's default endpoint has to be the constructor's default endpoint.
///
/// `meka account add` shows this URL as the value an empty answer accepts, and each provider
/// reads the constant directly, so the backend-name mapping is the one joint where they can
/// disagree. A wrong arm here compiles, passes every other test, and quietly tells every user
/// of that backend their requests go somewhere they do not.
#[test]
fn the_advertised_default_endpoint_is_the_one_the_backend_uses() {
    assert_eq!(
        default_base_url(Backend::AnthropicMessages),
        DEFAULT_ANTHROPIC_BASE_URL
    );
    assert_eq!(
        default_base_url(Backend::ClaudeSubscription),
        DEFAULT_ANTHROPIC_BASE_URL
    );
    assert_eq!(
        default_base_url(Backend::OpenAiChatCompletions),
        DEFAULT_OPENAI_BASE_URL
    );
    // The two OpenAI protocols share a default host: `openai-responses` is a different wire
    // format against the same API, not a different service. Aiming it at the subscription's
    // `chatgpt.com` would compile and pass a mere is-some check, so it is named explicitly.
    assert_eq!(
        default_base_url(Backend::OpenAiResponses),
        DEFAULT_OPENAI_BASE_URL
    );
    assert_eq!(
        default_base_url(Backend::ChatGptSubscription),
        DEFAULT_CHATGPT_BASE_URL
    );
    assert_eq!(
        default_base_url(Backend::GeminiInteractions),
        DEFAULT_GEMINI_BASE_URL
    );
    assert_eq!(
        default_base_url(Backend::GoogleAiSubscription),
        DEFAULT_CLOUD_CODE_BASE_URL
    );
}

#[test]
fn an_unconfigured_effort_is_omitted_so_the_provider_applies_its_own() {
    // The whole policy: Meka names a tier only when the profile did. It cannot know which tiers
    // a given endpoint implements - `anthropic-messages` and `openai-chat-completions` reach
    // any compatible server - and an unimplemented tier is a rejected request, not a
    // graceful ignore.
    assert_eq!(resolve_effort_level(None), None);
    // A blank override reads as unset rather than as an empty wire value the API would reject.
    assert_eq!(resolve_effort_level(Some("")), None);
    assert_eq!(resolve_effort_level(Some("   ")), None);
    // A configured value is absolute: verbatim, trimmed and lowercased, never clamped, and
    // never rejected for the model it is aimed at.
    assert_eq!(
        resolve_effort_level(Some("medium")).as_deref(),
        Some("medium")
    );
    assert_eq!(
        resolve_effort_level(Some("  XHigh ")).as_deref(),
        Some("xhigh")
    );
    assert_eq!(resolve_effort_level(Some("max")).as_deref(), Some("max"));
}

#[test]
fn user_with_images_appends_image_blocks_after_text() {
    let images = vec![
        ImageSource::Base64 {
            media_type: "image/png".to_string(),
            data: "AAAA".to_string(),
        },
        ImageSource::Base64 {
            media_type: "image/jpeg".to_string(),
            data: "BBBB".to_string(),
        },
    ];
    let message = Message::user_with_images("look at these", images);
    assert_eq!(message.role, Role::User);
    assert_eq!(message.content.len(), 3);
    assert!(
        matches!(&message.content[0], ContentBlock::Text { text, .. } if text == "look at these")
    );
    assert!(
        matches!(&message.content[1], ContentBlock::Image { source } if source.media_type() == "image/png")
    );
    assert!(
        matches!(&message.content[2], ContentBlock::Image { source } if source.media_type() == "image/jpeg")
    );
    // No images yields the same shape as `Message::user`.
    assert_eq!(Message::user_with_images("hi", vec![]).content.len(), 1);
}

/// Every shape survives a round trip, and `Sealed` omits an id it does not have.
///
/// Named for what it can actually check: serde reads only this shape, and only the migration
/// module knows any other. The `skip_serializing_if` is the part worth pinning -- drop it and
/// every id-less sealed block starts writing `"id":null` into the log.
#[test]
fn every_opaque_shape_round_trips_and_an_absent_id_is_not_written() {
    for (stored, expected) in [
        (
            r#"{"type":"thinking","parts":[{"kind":"reasoning","text":"hmm"}],"opaque":{"type":"signed","signature":"SIG"}}"#,
            OpaqueReasoning::Signed {
                signature: "SIG".to_string(),
            },
        ),
        (
            r#"{"type":"thinking","parts":[{"kind":"reasoning","text":"s"}],"opaque":{"type":"sealed","encrypted_content":"E","origin":"https://chatgpt.com"}}"#,
            OpaqueReasoning::Sealed {
                encrypted_content: "E".to_string(),
                id: None,
                origin: Some("https://chatgpt.com".to_string()),
            },
        ),
        (
            r#"{"type":"thinking","parts":[{"kind":"reasoning","text":"s"}],"opaque":{"type":"sealed","encrypted_content":"E","origin":null}}"#,
            OpaqueReasoning::Sealed {
                encrypted_content: "E".to_string(),
                id: None,
                origin: None,
            },
        ),
        (
            r#"{"type":"thinking","parts":[{"kind":"summary","text":"s"}],"opaque":{"type":"thought_signature","signature":"G","origin":"https://generativelanguage.googleapis.com"}}"#,
            OpaqueReasoning::ThoughtSignature {
                signature: "G".to_string(),
                origin: Some("https://generativelanguage.googleapis.com".to_string()),
            },
        ),
        (
            r#"{"type":"thinking","parts":[{"kind":"summary","text":"s"}],"opaque":{"type":"thought_signature","signature":"G","origin":null}}"#,
            OpaqueReasoning::ThoughtSignature {
                signature: "G".to_string(),
                origin: None,
            },
        ),
        (
            r#"{"type":"thinking","parts":[{"kind":"reasoning","text":"r"}],"opaque":{"type":"verbatim"}}"#,
            OpaqueReasoning::Verbatim,
        ),
    ] {
        let block: ContentBlock = serde_json::from_str(stored).expect("must load");
        assert!(
            matches!(&block, ContentBlock::Thinking { opaque: Some(opaque), .. }
                if *opaque == expected),
            "got {block:?}"
        );
        assert_eq!(
            serde_json::to_string(&block).expect("serialize"),
            stored,
            "an absent id must not be written back as null"
        );
    }
}

/// A sealed block that does not say which endpoint sealed it is a shape only an older build
/// wrote, which the migration converts; read as an unknown origin here it would be a second
/// place that knows the old shape.
#[test]
fn a_sealed_block_without_its_origin_does_not_load() {
    let stored = r#"{"type":"thinking","parts":[{"kind":"reasoning","text":"s"}],"opaque":{"type":"sealed","encrypted_content":"E"}}"#;
    assert!(serde_json::from_str::<ContentBlock>(stored).is_err());
}

#[test]
fn without_tool_use_keeps_text_and_thinking_drops_tool_use() {
    let message = Message {
        role: Role::Assistant,
        content: vec![
            ContentBlock::Thinking {
                parts: vec![meka_base::conversation::ReasoningPart::reasoning("hmm")],
                opaque: None,
                provider_fields: None,
            },
            ContentBlock::Text {
                text: "let me check".to_string(),
                provider_fields: None,
            },
            ContentBlock::ToolUse {
                id: "call_1".to_string(),
                name: "file_read".to_string(),
                input: serde_json::json!({}),
                unparsed: None,
                provider_fields: None,
            },
        ],
        provider_fields: None,
    };
    let stripped = message.without_tool_use();
    assert_eq!(stripped.role, Role::Assistant);
    assert_eq!(stripped.content.len(), 2);
    assert!(matches!(
        &stripped.content[0],
        ContentBlock::Thinking { .. }
    ));
    assert!(
        matches!(&stripped.content[1], ContentBlock::Text { text, .. } if text == "let me check")
    );
    // A tool-use-only message strips to empty content.
    let only_tool = Message {
        role: Role::Assistant,
        content: vec![ContentBlock::ToolUse {
            id: "call_2".to_string(),
            name: "x".to_string(),
            input: serde_json::json!({}),
            unparsed: None,
            provider_fields: None,
        }],
        provider_fields: None,
    };
    assert!(only_tool.without_tool_use().content.is_empty());
}

#[test]
fn auth_credential_json_round_trip() {
    // `AuthCredential` is serialized to JSON for storage in `account_credentials`; both
    // variants must survive a round-trip intact.
    let api_key = AuthCredential::ApiKey("sk-test".to_string());
    let json = serde_json::to_string(&api_key).expect("serialize ApiKey");
    match serde_json::from_str::<AuthCredential>(&json).expect("deserialize ApiKey") {
        AuthCredential::ApiKey(key) => assert_eq!(key, "sk-test"),
        other => panic!("expected ApiKey, got {other:?}"),
    }

    let oauth = AuthCredential::OAuthToken {
        access_token: "access".to_string(),
        refresh_token: Some("refresh".to_string()),
        expires_at: Some(1_700_000_000_000),
        account_id: Some("acct".to_string()),
        scopes: None,
    };
    let json = serde_json::to_string(&oauth).expect("serialize OAuthToken");
    match serde_json::from_str::<AuthCredential>(&json).expect("deserialize OAuthToken") {
        AuthCredential::OAuthToken {
            access_token,
            refresh_token,
            expires_at,
            account_id,
            ..
        } => {
            assert_eq!(access_token, "access");
            assert_eq!(refresh_token.as_deref(), Some("refresh"));
            assert_eq!(expires_at, Some(1_700_000_000_000));
            assert_eq!(account_id.as_deref(), Some("acct"));
        }
        other => panic!("expected OAuthToken, got {other:?}"),
    }
}

/// Arguments are a JSON object or the call is refused with what the model sent: valid JSON of
/// another type is not arguments, nor, in a whole reply, a value that is not the string the
/// wire defines, nor none at all. An empty string is a call with no arguments.
#[test]
fn arguments_that_are_not_an_object_are_refused_with_what_was_sent() {
    assert_eq!(
        finalize_tool_arguments("t", "  ").expect("no arguments"),
        serde_json::json!({})
    );
    let refused = finalize_tool_arguments("t", "[1, 2]").expect_err("a list");
    assert_eq!(refused.text.as_deref(), Some("[1, 2]"));
    assert_eq!(refused.error, "the arguments are not a JSON object");
    let object = serde_json::json!({"path": "a"});
    let refused = arguments_from_reply("t", Some(&object)).expect_err("not a string");
    assert_eq!(refused.text.as_deref(), Some(r#"{"path":"a"}"#));
    assert_eq!(refused.error, "the arguments are not a string");
    let refused = arguments_from_reply("t", None).expect_err("none");
    assert_eq!(refused.text, None);
    assert_eq!(
        arguments_from_reply("t", Some(&serde_json::json!(r#"{"path": "a"}"#)))
            .expect("a string of an object"),
        object
    );
}

/// A tool call with unparseable JSON arguments must be refused via
/// [`StreamEvent::ToolCallRefused`] rather than replayed with an empty input object (which would
/// run the tool on whatever defaults it happens to tolerate).
#[tokio::test]
async fn finalize_tool_call_accumulators_rejects_invalid_json() {
    let mut accumulators = std::collections::HashMap::new();
    accumulators.insert(0, ToolCallAccumulator {
        id: Some("call-1".to_string()),
        name: Some("file_read".to_string()),
        arguments: "{not json".to_string(),
        carried_arguments: true,
        ..ToolCallAccumulator::default()
    });

    let (sender, mut receiver) = mpsc::channel::<StreamEvent>(16);
    let has_tools = finalize_tool_call_accumulators(&mut accumulators, &sender).await;
    assert!(has_tools, "accumulator was non-empty");

    let first = receiver.try_recv().expect("ToolUseStart emitted first");
    assert!(
        matches!(first, StreamEvent::ToolUseStart { .. }),
        "expected ToolUseStart, got {first:?}"
    );

    let second = receiver.try_recv().expect("follow-up event");
    match second {
        StreamEvent::ToolCallRefused {
            id, name, unparsed, ..
        } => {
            assert_eq!(id, "call-1");
            assert_eq!(name, "file_read");
            assert!(unparsed.error.starts_with("invalid JSON arguments"));
            assert_eq!(
                unparsed.text.as_deref(),
                Some("{not json"),
                "what was sent is kept"
            );
        }
        other => panic!("expected ToolCallRefused, got {other:?}"),
    }

    assert!(
        receiver.try_recv().is_err(),
        "no further events after rejection"
    );
}

#[tokio::test]
async fn finalize_tool_call_accumulators_passes_valid_json() {
    let mut accumulators = std::collections::HashMap::new();
    accumulators.insert(0, ToolCallAccumulator {
        id: Some("call-2".to_string()),
        name: Some("file_read".to_string()),
        arguments: r#"{"path": "/tmp/x"}"#.to_string(),
        carried_arguments: true,
        ..ToolCallAccumulator::default()
    });

    let (sender, mut receiver) = mpsc::channel::<StreamEvent>(16);
    finalize_tool_call_accumulators(&mut accumulators, &sender).await;

    let first = receiver.try_recv().expect("ToolUseStart");
    assert!(matches!(first, StreamEvent::ToolUseStart { .. }));

    match receiver.try_recv().expect("ToolUseEnd") {
        StreamEvent::ToolUseEnd { input, .. } => {
            assert_eq!(input["path"], "/tmp/x");
        }
        other => panic!("expected ToolUseEnd, got {other:?}"),
    }
}

#[test]
fn a_user_message_carries_its_text() {
    let message = Message::user("hello");
    assert_eq!(message.role, Role::User);
    assert_eq!(message.text_content(), "hello");
}

#[test]
fn an_assistant_text_message_carries_its_text() {
    let message = Message::assistant_text("response");
    assert_eq!(message.role, Role::Assistant);
    assert_eq!(message.text_content(), "response");
}

#[test]
fn message_tool_uses() {
    let message = Message {
        role: Role::Assistant,
        content: vec![
            ContentBlock::Text {
                text: "I'll read that file.".to_string(),
                provider_fields: None,
            },
            ContentBlock::ToolUse {
                id: "call_1".to_string(),
                name: "file_read".to_string(),
                input: serde_json::json!({"path": "/tmp/test.txt"}),
                unparsed: None,
                provider_fields: None,
            },
        ],
        provider_fields: None,
    };
    assert_eq!(message.tool_uses().len(), 1);
}

#[test]
fn a_text_block_round_trips_through_serde() {
    let block = ContentBlock::Text {
        text: "hello".to_string(),
        provider_fields: None,
    };
    let json = serde_json::to_string(&block).expect("should serialize");
    let deserialized: ContentBlock = serde_json::from_str(&json).expect("should deserialize");

    if let ContentBlock::Text { text, .. } = deserialized {
        assert_eq!(text, "hello");
    } else {
        panic!("expected Text block");
    }
}

#[test]
fn message_serialization_roundtrip() {
    let message = Message {
        role: Role::Assistant,
        content: vec![
            ContentBlock::Text {
                text: "Let me read that.".to_string(),
                provider_fields: None,
            },
            ContentBlock::ToolUse {
                id: "call_1".to_string(),
                name: "file_read".to_string(),
                input: serde_json::json!({"path": "/tmp/test"}),
                unparsed: None,
                provider_fields: None,
            },
        ],
        provider_fields: None,
    };

    let json = serde_json::to_string(&message).expect("should serialize");
    let deserialized: Message = serde_json::from_str(&json).expect("should deserialize");

    assert_eq!(deserialized.role, Role::Assistant);
    assert_eq!(deserialized.content.len(), 2);
    assert_eq!(deserialized.text_content(), "Let me read that.");
}

/// Every backend must actually build with the credential it takes, and names the model it was built
/// for: the agent reads that name off the provider to see a change of model.
///
/// Iterating [`Backend::ALL`] rather than naming seven backends is the point: an eighth is covered
/// the day it is added.
#[test]
fn every_supported_backend_builds() {
    for backend in Backend::ALL {
        // Hand each backend the credential shape it accepts; the mismatch cases are asserted
        // by `every_supported_backend_refuses_the_credential_kind_it_does_not_take`.
        let credential = if backend.name().ends_with("-subscription") {
            AuthCredential::OAuthToken {
                access_token: "token".to_string(),
                refresh_token: None,
                expires_at: None,
                account_id: None,
                scopes: None,
            }
        } else {
            AuthCredential::ApiKey("key".to_string())
        };
        let built = ProviderBuilder::new(backend, credential, "some-model")
            .credential_key(Some("work".to_string()))
            .device_id("a".repeat(64))
            .build();
        assert!(
            built.is_ok(),
            "{backend} is supported but does not build: {:?}",
            built.err()
        );
        assert_eq!(
            built.ok().as_ref().and_then(|provider| provider.model()),
            Some("some-model"),
            "{backend} does not name the model it was built for"
        );
    }
}

/// Every backend maps the profile's `deferred_tools` to how its wire carries a load: `append` and
/// `indirect` the same everywhere, and `native` to the mechanism its protocol has, a reference on
/// the Messages wire and the search item on the Responses and Interactions wires. The two
/// protocols with none are never handed `native`, which the profile's read refuses.
#[test]
fn every_backend_maps_deferred_tools_to_its_wire_s_delivery() {
    use meka_base::config::DeferredTools;
    for backend in Backend::ALL {
        let delivery = |setting: DeferredTools| {
            let credential = if backend.name().ends_with("-subscription") {
                AuthCredential::OAuthToken {
                    access_token: "token".to_string(),
                    refresh_token: None,
                    expires_at: None,
                    account_id: None,
                    scopes: None,
                }
            } else {
                AuthCredential::ApiKey("key".to_string())
            };
            ProviderBuilder::new(backend, credential, "some-model")
                .credential_key(Some("work".to_string()))
                .device_id("a".repeat(64))
                .deferred_tools(setting)
                .build()
                .expect("builds")
                .deferred_tool_delivery()
        };
        assert_eq!(
            delivery(DeferredTools::Append),
            DeferredToolDelivery::Appended,
            "{backend}"
        );
        assert_eq!(
            delivery(DeferredTools::Indirect),
            DeferredToolDelivery::Indirect,
            "{backend}"
        );
        let native = match backend {
            Backend::AnthropicMessages | Backend::ClaudeSubscription => {
                Some(DeferredToolDelivery::Referenced)
            }
            Backend::OpenAiResponses
            | Backend::ChatGptSubscription
            | Backend::GeminiInteractions => Some(DeferredToolDelivery::Searched),
            Backend::OpenAiChatCompletions | Backend::GoogleAiSubscription => None,
        };
        assert_eq!(native.is_some(), backend.loads_deferred_tools_natively());
        if let Some(native) = native {
            assert_eq!(delivery(DeferredTools::Native), native, "{backend}");
        }
    }
}

/// A deferred tool is loaded with a tool the model holds: `tool_load` wherever it has a use, the
/// endpoint's search item by name where that loads, and a keyword search where what it finds is
/// answered by reference and there is no `tool_load`. A search loads nothing where a load answers
/// with text, and nothing loads for a model with neither tool.
#[test]
fn a_deferred_tool_is_loaded_with_a_tool_the_model_holds() {
    use DeferredToolDelivery::{Appended, Indirect, Referenced, Searched};
    use Loader::{Load, SearchByNames, SearchByQuery};
    // both held, `tool_load` alone, `tool_search` alone
    for (delivery, expected) in [
        (Appended, [Some(Load), Some(Load), None]),
        (Referenced, [Some(Load), Some(Load), Some(SearchByQuery)]),
        (Searched, [Some(SearchByNames), None, Some(SearchByNames)]),
        (Indirect, [Some(Load), Some(Load), None]),
    ] {
        for (held, expected) in [
            &[LOAD_TOOL_NAME, SEARCH_TOOL_NAME][..],
            &[LOAD_TOOL_NAME][..],
            &[SEARCH_TOOL_NAME][..],
        ]
        .into_iter()
        .zip(expected)
        {
            assert_eq!(
                delivery.loads_with(|name| held.contains(&name)),
                expected,
                "{delivery:?} {held:?}"
            );
        }
        assert_eq!(delivery.loads_with(|_| false), None, "{delivery:?}");
    }
}

/// A reference loads a tool only where the wire turns it into the definition: in a result made
/// of references alone where the endpoint expands them where they sit, in a result of the
/// search item where only that item's result declares, and under no other delivery.
#[test]
fn a_reference_is_expanded_only_where_the_wire_turns_it_into_a_definition() {
    use DeferredToolDelivery::{Appended, Indirect, Referenced, Searched};
    use meka_base::conversation::ToolResultContent;
    let reference = |name: &str| ToolResultContent::ToolReference {
        tool_name: name.to_string(),
    };
    let text = || ToolResultContent::Text {
        text: "words".to_string(),
    };
    let alone = [reference("mcp__kv__a"), reference("mcp__kv__b")];
    let mixed = [reference("mcp__kv__a"), text()];
    let both = ["mcp__kv__a", "mcp__kv__b"];

    for tool in [LOAD_TOOL_NAME, SEARCH_TOOL_NAME, "file_read"] {
        assert_eq!(Referenced.references_expanded(tool, &alone), both, "{tool}");
        assert!(
            Referenced.references_expanded(tool, &mixed).is_empty(),
            "{tool}"
        );
        for delivery in [Appended, Indirect] {
            assert!(
                delivery.references_expanded(tool, &alone).is_empty(),
                "{delivery:?} {tool}"
            );
        }
    }
    assert_eq!(Searched.references_expanded(SEARCH_TOOL_NAME, &alone), both);
    assert_eq!(Searched.references_expanded(SEARCH_TOOL_NAME, &mixed), [
        "mcp__kv__a"
    ]);
    for tool in [LOAD_TOOL_NAME, "file_read"] {
        assert!(
            Searched.references_expanded(tool, &alone).is_empty(),
            "{tool}"
        );
    }
}

/// Every backend refuses the credential kind it cannot serve, and names one that can.
///
/// The inverse of [`every_supported_backend_builds`], and iterating the list for the same reason:
/// an eighth backend is covered the day it is added.
///
/// A backend silently *accepting* an OAuth bundle it cannot serve would keep the bearer, discard
/// `refresh_token` and `expires_at`, and be constructed with no `token_store`, so the credential
/// could never refresh and the profile would stop working at expiry with nothing naming why.
#[test]
fn every_supported_backend_refuses_the_credential_kind_it_does_not_take() {
    for backend in Backend::ALL {
        // The same rule `every_supported_backend_builds` pairs by, read the other way round.
        let takes_oauth = backend.name().ends_with("-subscription");
        let mismatched = if takes_oauth {
            AuthCredential::ApiKey("key".to_string())
        } else {
            AuthCredential::OAuthToken {
                access_token: "token".to_string(),
                refresh_token: Some("refresh".to_string()),
                expires_at: None,
                account_id: None,
                scopes: None,
            }
        };
        let Err(error) = ProviderBuilder::new(backend, mismatched, "some-model")
            .device_id("a".repeat(64))
            .build()
        else {
            panic!("{backend} accepted the credential kind it cannot serve");
        };
        let message = error.to_string();
        assert!(
            message.contains(backend.name()),
            "{backend}'s refusal does not name it: {message}"
        );
        // Naming a backend that *does* take this credential is what makes the refusal
        // actionable: without it the user is told what is wrong and not what to switch to.
        assert!(
            Backend::ALL
                .iter()
                .any(|other| *other != backend && message.contains(other.name())),
            "{backend}'s refusal names no backend to switch to: {message}"
        );
    }
}

#[test]
fn a_chat_completions_profile_builds_from_an_api_key() {
    let result = ProviderBuilder::new(
        Backend::OpenAiChatCompletions,
        AuthCredential::ApiKey("key".to_string()),
        "gpt-4o",
    )
    .device_id("a".repeat(64))
    .build();
    assert!(result.is_ok());
}

#[test]
fn an_anthropic_messages_profile_builds_from_an_api_key() {
    let result = ProviderBuilder::new(
        Backend::AnthropicMessages,
        AuthCredential::ApiKey("key".to_string()),
        "claude-sonnet-4-20250514",
    )
    .thinking(ThinkingMode::Off, 10000)
    .build();
    assert!(result.is_ok());
}

#[test]
fn a_claude_subscription_profile_builds_from_an_oauth_token() {
    let result = ProviderBuilder::new(
        Backend::ClaudeSubscription,
        AuthCredential::OAuthToken {
            access_token: "sk-ant-oat01-test".to_string(),
            refresh_token: None,
            expires_at: None,
            account_id: None,
            scopes: None,
        },
        "claude-sonnet-4-20250514",
    )
    .credential_key(Some("work".to_string()))
    .device_id("a".repeat(64))
    .build();
    assert!(result.is_ok());
}

#[test]
fn anthropic_messages_refuses_an_oauth_token() {
    let result = ProviderBuilder::new(
        Backend::AnthropicMessages,
        AuthCredential::OAuthToken {
            access_token: "sk-ant-oat01-test".to_string(),
            refresh_token: None,
            expires_at: None,
            account_id: None,
            scopes: None,
        },
        "claude-sonnet-4-20250514",
    )
    .build();
    assert!(result.is_err());
}

/// The refusal is the other API-key backends' sentence, naming the backend that bills a Google
/// subscription.
#[test]
fn gemini_interactions_refuses_an_oauth_token() {
    let result = ProviderBuilder::new(
        Backend::GeminiInteractions,
        AuthCredential::OAuthToken {
            access_token: "token".to_string(),
            refresh_token: None,
            expires_at: None,
            account_id: None,
            scopes: None,
        },
        "gemini-4-neon",
    )
    .build();
    assert!(
        matches!(&result, Err(meka_base::error::MekaError::Config(message))
            if message == "backend 'gemini-interactions' takes an API key, not an OAuth token; \
                           'google-ai-subscription' bills a subscription"),
        "{:?}",
        result.err()
    );
}

#[test]
fn claude_subscription_refuses_an_api_key() {
    let result = ProviderBuilder::new(
        Backend::ClaudeSubscription,
        AuthCredential::ApiKey("sk-ant-api03-test".to_string()),
        "claude-sonnet-4-20250514",
    )
    .build();
    assert!(result.is_err());
}

#[test]
fn a_chatgpt_subscription_profile_builds_from_an_oauth_token() {
    let result = ProviderBuilder::new(
        Backend::ChatGptSubscription,
        AuthCredential::OAuthToken {
            access_token: "codex-access".to_string(),
            refresh_token: Some("codex-refresh".to_string()),
            expires_at: Some(now_ms_in_far_future()),
            account_id: Some("workspace-1".to_string()),
            scopes: None,
        },
        "gpt-5",
    )
    .credential_key(Some("work".to_string()))
    .effort(Some("high".to_string()))
    .build();
    assert!(result.is_ok());
}

/// A subscription provider is built only with the account its credential is stored under.
///
/// It writes refreshed tokens back to that `account_credentials` row. A default in its place
/// (the backend name) would be a second answer to a question the registry already answers: the row
/// would be one no account names, `account list` would report it as an orphan, and the real
/// account's credential would stay stale.
#[test]
fn a_subscription_provider_is_not_built_without_the_account_its_credential_lives_under() {
    for backend in [
        Backend::ClaudeSubscription,
        Backend::ChatGptSubscription,
        Backend::GoogleAiSubscription,
    ] {
        let builder = || {
            ProviderBuilder::new(
                backend,
                AuthCredential::OAuthToken {
                    access_token: "token".to_string(),
                    refresh_token: None,
                    expires_at: None,
                    account_id: None,
                    scopes: None,
                },
                "some-model",
            )
            .device_id("a".repeat(64))
        };
        let Err(error) = builder().build() else {
            panic!("{backend} built with no account to write refreshed tokens to");
        };
        assert!(error.to_string().contains("account"), "{error}");
        assert!(
            builder()
                .credential_key(Some("work".to_string()))
                .build()
                .is_ok(),
            "{backend} builds once the account is named"
        );
    }
}

/// The registry refuses a profile whose model is the empty string the way it refuses one with
/// no model: `""` is valid TOML that `is_none()` does not see, and it would go to the provider
/// as the model's name.
#[tokio::test]
async fn the_registry_refuses_a_profile_whose_model_is_empty() {
    let mut profiles = profiles(&["blank", "named"]);
    profiles.profile("blank").model = Some(String::new());
    profiles.profile("named").model = Some("some-model".to_string());
    let registry = provider_registry_for_test(profiles).await;
    for account in ["blank", "named"] {
        registry
            .token_store
            .save_account_credential(account, &AuthCredential::ApiKey("key".to_string()))
            .await
            .expect("save");
    }
    let Err(error) = registry.resolve("blank").await else {
        panic!("an empty model was handed to a provider");
    };
    assert!(error.to_string().contains("names no model"), "{error}");
    assert!(
        registry.resolve("named").await.is_ok(),
        "a profile that names a model resolves"
    );
}

#[test]
fn chatgpt_subscription_refuses_an_api_key() {
    let result = ProviderBuilder::new(
        Backend::ChatGptSubscription,
        AuthCredential::ApiKey("sk-...".to_string()),
        "gpt-5",
    )
    .build();
    assert!(result.is_err());
}

#[test]
fn a_google_ai_subscription_profile_builds_from_an_oauth_token() {
    let result = ProviderBuilder::new(
        Backend::GoogleAiSubscription,
        AuthCredential::OAuthToken {
            access_token: "google-access".to_string(),
            refresh_token: Some("google-refresh".to_string()),
            expires_at: Some(now_ms_in_far_future()),
            account_id: None,
            scopes: None,
        },
        "gemini-4-neon-high",
    )
    .credential_key(Some("work".to_string()))
    .build();
    assert!(result.is_ok());
}

/// The refusal names the backend that bills a Google API key.
#[test]
fn google_ai_subscription_refuses_an_api_key() {
    let result = ProviderBuilder::new(
        Backend::GoogleAiSubscription,
        AuthCredential::ApiKey("AIza...".to_string()),
        "gemini-4-neon-high",
    )
    .build();
    assert!(
        matches!(&result, Err(meka_base::error::MekaError::Config(message))
            if message == "backend 'google-ai-subscription' takes an OAuth token, not an API \
                           key; use 'gemini-interactions' to bill an API key"),
        "{:?}",
        result.err()
    );
}

fn now_ms_in_far_future() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64 + 86_400_000)
        .unwrap_or(0)
}

/// A thinking block that completes after text has streamed is stored after that text, with
/// the rest of the text behind it, so the message holds the blocks as the wire sent them and
/// a replay reads as the live turn did.
#[test]
fn a_thinking_block_mid_text_keeps_the_text_ahead_of_it() {
    let mut accumulator = MessageAccumulator::new();
    for event in [
        StreamEvent::TextDelta("Short".into()),
        StreamEvent::ThinkingDelta(" it.".into()),
        StreamEvent::ThinkingComplete {
            opaque: None,
            provider_fields: None,
        },
        StreamEvent::TextDelta(" answer".into()),
        StreamEvent::RedactedThinking {
            data: "sealed".into(),
            provider_fields: None,
        },
        StreamEvent::TextDelta(" done".into()),
    ] {
        accumulator.push(event);
    }
    assert_eq!(accumulator.finish().message.content, vec![
        ContentBlock::Text {
            text: "Short".into(),
            provider_fields: None,
        },
        ContentBlock::Thinking {
            parts: vec![meka_base::conversation::ReasoningPart::reasoning(" it.")],
            opaque: None,
            provider_fields: None,
        },
        ContentBlock::Text {
            text: " answer".into(),
            provider_fields: None,
        },
        ContentBlock::RedactedThinking {
            data: "sealed".into(),
            provider_fields: None,
        },
        ContentBlock::Text {
            text: " done".into(),
            provider_fields: None,
        },
    ]);
}

/// A thinking block that is dropped, empty and with nothing to carry, leaves the text around
/// it whole.
#[test]
fn a_dropped_thinking_block_does_not_split_the_text() {
    let mut accumulator = MessageAccumulator::new();
    for event in [
        StreamEvent::TextDelta("one ".into()),
        StreamEvent::ThinkingComplete {
            opaque: None,
            provider_fields: None,
        },
        StreamEvent::TextDelta("piece".into()),
    ] {
        accumulator.push(event);
    }
    assert_eq!(accumulator.finish().message.content, vec![
        ContentBlock::Text {
            text: "one piece".into(),
            provider_fields: None,
        }
    ]);
}
