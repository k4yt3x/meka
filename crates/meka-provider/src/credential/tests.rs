use super::*;

/// A credential rejected after its one refresh is a login to redo, which every surface can
/// tell from an anonymous upstream failure: it has the kind of a refusal the caller acts on,
/// its sentence names the account and the remedy without the upstream's words, and it is not
/// the unavailability a fallback profile stands in for, since no other profile can sign in.
#[test]
fn a_credential_rejected_after_its_refresh_is_a_login_to_redo() {
    let rejection = meka_base::error::provider_http_error(
        reqwest::StatusCode::UNAUTHORIZED,
        r#"{"error":{"type":"authentication_error","account_uuid":"acct-0f3c"}}"#,
        None,
        ProviderRequest::Completion,
        None,
    );
    let error = with_login_remedy(rejection, "work");

    assert_eq!(error.kind(), meka_base::error::ErrorKind::InvalidBody);
    assert!(!error.is_profile_unavailable());
    assert_eq!(
        error.sentence(),
        "account 'work' must sign in again; run `meka account login work`"
    );
    assert!(
        error
            .upstream_body()
            .is_some_and(|body| body.contains("acct-0f3c")),
        "the upstream's words stay with the error, for the log and a relay"
    );
}

/// A stop must reach a request the provider is still answering. The wait for a response is
/// the one place a whole reply spends its time and nothing else on this side may end it, so
/// the send is raced against the token here, where every request goes out. The peer holds
/// the connection open and never answers, which is what a model still generating looks like
/// from this side.
#[tokio::test]
async fn a_stop_ends_the_wait_for_a_response_at_once() {
    struct NoRefresh;
    impl RefreshesCredential for NoRefresh {}

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    let peer = tokio::spawn(async move {
        let (_socket, _) = listener.accept().await.expect("accept");
        std::future::pending::<()>().await;
    });
    let client = reqwest::Client::new();
    let cancellation = tokio_util::sync::CancellationToken::new();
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
        send_with_one_refresh(
            &NoRefresh,
            meka_base::error::ProviderRequest::Completion,
            |error| MekaError::Provider(error.to_string()),
            || async { Ok(client.get(format!("http://{address}/v1/messages"))) },
            &cancellation,
        ),
    )
    .await
    .expect("the stop must end the wait, not the test's own deadline");
    stop.await.expect("the stop landed");
    assert!(
        matches!(outcome, Err(MekaError::Interrupted)),
        "a stop is reported as the interruption it is: {outcome:?}"
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "the stop must end the wait at once, not when the peer gives up: {:?}",
        started.elapsed()
    );
    peer.abort();
}

/// The refresher is told the bearer the rejected request carried, read off the request as
/// built rather than off the credential, which a sibling request may have refreshed by the
/// time the rejection lands; and the retry goes out on what the refresher installed.
#[tokio::test]
async fn the_refresher_is_told_the_bearer_the_refused_request_carried() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    struct Recording {
        seen: std::sync::Mutex<Vec<Option<String>>>,
    }
    #[async_trait::async_trait]
    impl RefreshesCredential for Recording {
        async fn refresh_after_rejection(&self, sent_authorization: Option<&str>) -> bool {
            meka_base::sync::lock(&self.seen).push(sent_authorization.map(str::to_string));
            true
        }
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    // The rejection closes its connection, so the retry opens another and is the second accept.
    let peer = tokio::spawn(async move {
        let mut bearers = Vec::new();
        for status in ["401 Unauthorized", "200 OK"] {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut head = Vec::new();
            let mut chunk = [0u8; 1024];
            while !head.ends_with(b"\r\n\r\n") {
                let read = socket.read(&mut chunk).await.expect("the request arrives");
                assert!(read > 0, "the client closed the connection");
                head.extend_from_slice(&chunk[..read]);
            }
            let head = String::from_utf8_lossy(&head).to_string();
            bearers.push(
                head.lines()
                    .find_map(|line| line.strip_prefix("authorization: "))
                    .map(str::to_string),
            );
            socket
                .write_all(
                    format!("HTTP/1.1 {status}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
                        .as_bytes(),
                )
                .await
                .expect("answer");
        }
        bearers
    });

    let recording = Recording {
        seen: std::sync::Mutex::new(Vec::new()),
    };
    let client = reqwest::Client::new();
    let attempts = std::sync::atomic::AtomicUsize::new(0);
    let response = send_with_one_refresh(
        &recording,
        meka_base::error::ProviderRequest::Completion,
        |error| MekaError::Provider(error.to_string()),
        || async {
            let attempt = attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(client.get(format!("http://{address}/v1/messages")).header(
                reqwest::header::AUTHORIZATION,
                format!("Bearer token-{attempt}"),
            ))
        },
        &tokio_util::sync::CancellationToken::new(),
    )
    .await
    .expect("the retry succeeds");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert_eq!(
        meka_base::sync::lock(&recording.seen).clone(),
        vec![Some("Bearer token-0".to_string())],
        "the refresher is told the bearer the rejected request carried"
    );
    assert_eq!(
        peer.await.expect("the peer saw both requests"),
        vec![
            Some("Bearer token-0".to_string()),
            Some("Bearer token-1".to_string())
        ],
        "the retry carries what the refresher installed"
    );
}

/// A credential the backend rejects for good has its reply read here, and that read is raced
/// against the token like the send: a peer that sent the 401 and withheld the body held a
/// canceled turn for as long as it pleased.
#[tokio::test]
async fn a_stop_ends_the_wait_for_a_rejections_body_at_once() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    struct NoRefresh;
    impl RefreshesCredential for NoRefresh {}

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
            .write_all(b"HTTP/1.1 401 Unauthorized\r\ncontent-length: 4\r\n\r\n")
            .await
            .expect("announce the rejection");
        std::future::pending::<()>().await;
    });
    let client = reqwest::Client::new();
    let cancellation = tokio_util::sync::CancellationToken::new();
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
        send_with_one_refresh(
            &NoRefresh,
            meka_base::error::ProviderRequest::Completion,
            |error| MekaError::Provider(error.to_string()),
            || async { Ok(client.get(format!("http://{address}/v1/messages"))) },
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
        "the stop must end the read at once, not when the peer gives up: {:?}",
        started.elapsed()
    );
    peer.abort();
}

/// A refresh that loses its swap adopts what the row holds only when that can authenticate the
/// request in hand.
///
/// "Superseded" is a statement about write order and nothing else, and adopting on write order
/// alone throws away a token the issuer has just minted in favor of one that may be dead or
/// may not even be the same kind of credential. The failure is quiet in both directions: an
/// expired adoption 401s the very request it was fetched for, and an API key adopted into a
/// subscription profile is sent as a bearer token that endpoint has never accepted.
#[tokio::test]
async fn a_superseding_credential_is_adopted_only_when_it_can_authenticate() {
    let store = meka_store::Store::for_test().await;
    let token_store = store.token_store();
    let oauth = |access: &str, expires_at: Option<i64>| AuthCredential::OAuthToken {
        access_token: access.to_string(),
        refresh_token: Some("refresh".to_string()),
        expires_at,
        account_id: None,
        scopes: None,
    };
    let hour = 3_600_000;
    let minted = || oauth("just-minted", Some(now_epoch_millis() + hour));
    // Every case below is a lost swap: a version the row is no longer at, which is what a
    // sibling's write between the read and this swap leaves behind.
    let stale_version = Some("2000-01-01T00:00:00+00:00");
    let plant = async |credential: AuthCredential| {
        token_store
            .save_account_credential("work", &credential)
            .await
            .expect("plant what the winner left");
    };
    let access_token = |credential: &AuthCredential| match credential {
        AuthCredential::OAuthToken { access_token, .. } => access_token.clone(),
        AuthCredential::ApiKey(key) => key.clone(),
    };

    plant(oauth("theirs", Some(now_epoch_millis() + hour))).await;
    assert_eq!(
        access_token(
            &store_refreshed_credential(&token_store, "work", stale_version, minted()).await
        ),
        "theirs",
        "the premise: a live credential from the winner is the one to use"
    );

    plant(oauth("stale", Some(now_epoch_millis() - hour))).await;
    assert_eq!(
        access_token(
            &store_refreshed_credential(&token_store, "work", stale_version, minted()).await
        ),
        "just-minted",
        "a token that won the write and then expired cannot authenticate this request"
    );

    plant(AuthCredential::ApiKey("repurposed".to_string())).await;
    assert_eq!(
        access_token(
            &store_refreshed_credential(&token_store, "work", stale_version, minted()).await
        ),
        "just-minted",
        "and a profile somebody repurposed to an API key is not a newer version of this token"
    );
}
/// An issuer that omits `expires_in` is not promising the token is eternal. Reading `None` as
/// "valid forever" meant the refresh path was never entered, so the credential 401'd on every
/// request for the life of the process with nothing naming why.
#[test]
fn an_unlabeled_expiry_is_refreshed_rather_than_trusted_forever() {
    let now = 1_700_000_000_000;
    assert!(oauth_needs_refresh(None, true, now));

    // With no refresh token there is nothing to act on, so send it and let the 401 speak.
    assert!(!oauth_needs_refresh(None, false, now));

    // A stated expiry is still honored, skew included, and still refuses to refresh early.
    assert!(oauth_needs_refresh(Some(now + 60_000), true, now));
    assert!(!oauth_needs_refresh(Some(now + 600_000), true, now));

    // A `now` near the top of the range must not wrap into "not yet due".
    assert!(oauth_needs_refresh(Some(i64::MAX), true, i64::MAX));
}
/// And "due" has to stay a one-shot.
///
/// Handing `None` straight back out of a refresh whose issuer stated no expiry made the token
/// due again the instant it arrived, so every request re-entered the slow path -- credential
/// write lock, database re-read, full OAuth round trip -- serialized, rotating the refresh
/// token on each pass. The refresh paths stamp an assumed expiry instead.
#[test]
fn a_refresh_that_states_no_expiry_is_not_due_again_immediately() {
    let now = 1_700_000_000_000;
    assert!(
        !oauth_needs_refresh(Some(oauth_assumed_expiry(now)), true, now),
        "a token that just arrived must not already be due",
    );
    assert!(
        oauth_needs_refresh(
            Some(oauth_assumed_expiry(now)),
            true,
            epoch_millis_after(now, OAUTH_ASSUMED_LIFETIME)
        ),
        "but the assumption expires: it bounds staleness, it does not trust the token forever",
    );
}

/// A refresh as `scope` shapes it, against `endpoint`, read as the one member the tests need.
async fn refresh_with(
    endpoint: &testing::ScriptedTokenEndpoint,
    scope: Option<RefreshScope<'_>>,
) -> Result<serde_json::Value> {
    exchange_refresh_token(RefreshExchange {
        client: &reqwest::Client::new(),
        token_url: &endpoint.url,
        client_id: "a-client",
        refresh_token: "rt",
        account: "work",
        context: "OAuth token refresh",
        scope,
    })
    .await
}

/// A refresh names a scope only when its backend gives it one: a backend that names none sends
/// no `scope`, which asks the issuer for the grant as it stands. The whole body is pinned, order
/// included, since no other test reads it.
#[tokio::test]
async fn a_refresh_names_a_scope_only_when_its_backend_gives_it_one() {
    let granted = ("200 OK", r#"{"access_token":"fresh"}"#);
    let endpoint = testing::ScriptedTokenEndpoint::answering(&[granted, granted]).await;

    refresh_with(&endpoint, None).await.expect("a refresh");
    refresh_with(
        &endpoint,
        Some(RefreshScope {
            requested: "user:profile user:inference",
            after_invalid_scope: Some("user:inference"),
        }),
    )
    .await
    .expect("a refresh");

    assert_eq!(endpoint.requests(), [
        r#"{"client_id":"a-client","grant_type":"refresh_token","refresh_token":"rt"}"#,
        r#"{"client_id":"a-client","grant_type":"refresh_token","refresh_token":"rt","scope":"user:profile user:inference"}"#,
    ]);
}

/// An issuer that refuses the scope a refresh names is asked once more, for the other scope the
/// backend gave, with the same refresh token: the refusal spent nothing. Read from both shapes
/// the official client reads the code from.
#[tokio::test]
async fn a_refused_scope_is_asked_for_once_more_as_the_other_scope() {
    for refusal in [
        r#"{"error":"invalid_scope","error_description":"no such scope"}"#,
        r#"{"error":{"type":"invalid_scope","message":"no such scope"}}"#,
    ] {
        let endpoint = testing::ScriptedTokenEndpoint::answering(&[
            ("400 Bad Request", refusal),
            ("200 OK", r#"{"access_token":"fresh"}"#),
        ])
        .await;

        let answer = refresh_with(
            &endpoint,
            Some(RefreshScope {
                requested: "wide narrow",
                after_invalid_scope: Some("narrow"),
            }),
        )
        .await
        .expect("the second request is granted");

        assert_eq!(answer["access_token"], "fresh");
        assert_eq!(endpoint.requests(), [
            r#"{"client_id":"a-client","grant_type":"refresh_token","refresh_token":"rt","scope":"wide narrow"}"#,
            r#"{"client_id":"a-client","grant_type":"refresh_token","refresh_token":"rt","scope":"narrow"}"#,
        ]);
    }
}

/// A refusal stands, as the login to redo it is everywhere else, when there is nothing left to
/// ask: no other scope was given, the other scope was refused too, or the refusal is of something
/// other than the scope, which no other scope answers.
#[tokio::test]
async fn a_refusal_stands_when_no_other_scope_answers_it() {
    let refused_scope = ("400 Bad Request", r#"{"error":"invalid_scope"}"#);
    let refused_grant = ("400 Bad Request", r#"{"error":"invalid_grant"}"#);
    let unavailable = ("503 Service Unavailable", r#"{"error":"invalid_scope"}"#);
    for (answers, other, requests, spent) in [
        (vec![refused_scope], None, 1, true),
        (vec![refused_scope, refused_scope], Some("narrow"), 2, true),
        (vec![refused_grant], Some("narrow"), 1, true),
        (vec![unavailable], Some("narrow"), 1, false),
    ] {
        let endpoint = testing::ScriptedTokenEndpoint::answering(&answers).await;

        let error = refresh_with(
            &endpoint,
            Some(RefreshScope {
                requested: "wide narrow",
                after_invalid_scope: other,
            }),
        )
        .await
        .expect_err("nothing was granted");

        assert_eq!(
            matches!(error, MekaError::AccountLoginSpent { .. }),
            spent,
            "{answers:?} with {other:?}: {error}"
        );
        assert_eq!(
            endpoint.requests().len(),
            requests,
            "{answers:?} with {other:?}"
        );
    }
}
