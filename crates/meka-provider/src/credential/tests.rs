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
        async fn refresh_after_rejection(
            &self,
            sent_authorization: Option<&str>,
            _rejection: &MekaError,
        ) -> bool {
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
/// against the token like the send: unraced, a peer that sends the 401 and withholds the body
/// holds a canceled turn for as long as it pleases.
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
    let stale_version = "2000-01-01T00:00:00+00:00";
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

/// A credential held to its login refuses the row another login was stored in, wherever a refresh
/// comes to read it: ahead of the exchange, once the issuer refused the grant, and as the winner of
/// the swap. The row keeps the login it holds, even one whose token expires sooner than the token
/// in memory. What a sibling refreshed of the same login is adopted at each, and so is another
/// login by a credential held to none.
#[tokio::test]
async fn a_credential_held_to_its_login_refuses_the_row_of_another() {
    /// What the row is written over ahead of, as the refresh that reads it goes.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum AheadOf {
        TheExchange,
        ItsRefusal,
        TheSwap,
    }
    let hour = 3_600_000;
    let login = |access: &str, refresh: &str, hours: i64| AuthCredential::OAuthToken {
        access_token: access.to_string(),
        refresh_token: Some(refresh.to_string()),
        expires_at: Some(now_epoch_millis() + hours * hour),
        account_id: None,
        scopes: None,
    };
    let access_token = |credential: AuthCredential| match credential {
        AuthCredential::OAuthToken { access_token, .. } => access_token,
        AuthCredential::ApiKey(key) => key,
    };
    // What a rejected token is replaced with, or the refusal, and what the row holds after.
    let refreshed = async |held: bool, written: AheadOf, row: AuthCredential| {
        let store = meka_store::Store::for_test().await;
        let token_store = store.token_store();
        let save = async |credential: &AuthCredential| {
            token_store
                .save_account_credential("work", credential)
                .await
                .expect("write the row");
        };
        let mine = login("access-a", "refresh-a", 24);
        save(&mine).await;
        let credential = SubscriptionCredential::new(
            mine,
            Some(Arc::new(store.token_store())),
            "work".to_string(),
            "google-ai-subscription",
        );
        let credential = if held {
            credential.held_to_its_login()
        } else {
            credential
        };
        credential.note_rejected(None, &testing::rejection()).await;
        if written == AheadOf::TheExchange {
            save(&row).await;
        }
        let outcome = credential
            .ensure_valid(async |_grant| {
                if written != AheadOf::TheExchange {
                    save(&row).await;
                }
                match written {
                    AheadOf::ItsRefusal => Err(MekaError::AccountLoginSpent {
                        account: "work".to_string(),
                        message: "invalid_grant".to_string(),
                    }),
                    _ => Ok(login("minted", "refresh-a", 1)),
                }
            })
            .await
            .map(|access| access.access_token);
        let stored = token_store
            .load_account_credential_versioned("work")
            .await
            .expect("read the row")
            .expect("the row");
        (outcome, access_token(stored.credential))
    };

    for written in [AheadOf::TheExchange, AheadOf::ItsRefusal, AheadOf::TheSwap] {
        for hours in [1, 48] {
            let (outcome, stored) =
                refreshed(true, written, login("access-b", "refresh-b", hours)).await;
            assert!(
                matches!(&outcome, Err(MekaError::AccountSignedInAgain { account }) if account == "work"),
                "{written:?}, {hours} hours: {outcome:?}"
            );
            assert_eq!(stored, "access-b", "{written:?}, {hours} hours");
        }
        let (outcome, _) = refreshed(true, written, login("sibling", "refresh-a", 48)).await;
        assert_eq!(outcome.expect("the same login"), "sibling", "{written:?}");
        let (outcome, _) = refreshed(false, written, login("access-b", "refresh-b", 48)).await;
        assert_eq!(outcome.expect("held to none"), "access-b", "{written:?}");
    }
}

/// A refresh whose re-read ahead of the exchange failed reads the row again before it replaces it,
/// and a credential held to its login leaves a row it cannot tell to be of that login as it is:
/// another login stored while the exchange ran is refused, and a row that still cannot be read is
/// not written. A row of the same login is replaced. A credential held to none asks the row's
/// version alone and replaces each.
#[tokio::test]
async fn a_refresh_that_could_not_read_the_row_never_writes_over_another_login() {
    let login = |access: &str, refresh: &str| AuthCredential::OAuthToken {
        access_token: access.to_string(),
        refresh_token: Some(refresh.to_string()),
        expires_at: Some(now_epoch_millis() + 86_400_000),
        account_id: None,
        scopes: None,
    };
    // The outcome, and the access token the row then holds, or `None` for a row left unreadable.
    let refreshed = async |held: bool, stored_meanwhile: Option<AuthCredential>| {
        let store = meka_store::Store::for_test().await;
        let token_store = store.token_store();
        let mine = login("access-a", "refresh-a");
        token_store
            .save_account_credential("work", &mine)
            .await
            .expect("the row");
        let credential = SubscriptionCredential::new(
            mine,
            Some(Arc::new(store.token_store())),
            "work".to_string(),
            "google-ai-subscription",
        );
        let credential = if held {
            credential.held_to_its_login()
        } else {
            credential
        };
        credential.note_rejected(None, &testing::rejection()).await;
        token_store
            .damage_account_credential_for_test("work")
            .await
            .expect("damage the row");
        let outcome = credential
            .ensure_valid(async |_grant| {
                if let Some(credential) = &stored_meanwhile {
                    token_store
                        .save_account_credential("work", credential)
                        .await
                        .expect("a login lands");
                }
                Ok(login("minted", "refresh-a"))
            })
            .await
            .map(|access| access.access_token);
        let row = match token_store.load_account_credential("work").await {
            Ok(Some(AuthCredential::OAuthToken { access_token, .. })) => Some(access_token),
            Ok(other) => panic!("the row holds {other:?}"),
            Err(_) => None,
        };
        (outcome, row)
    };
    let minted = Some("minted".to_string());

    let (outcome, row) = refreshed(true, Some(login("access-b", "refresh-b"))).await;
    assert!(
        matches!(&outcome, Err(MekaError::AccountSignedInAgain { account }) if account == "work"),
        "{outcome:?}"
    );
    assert_eq!(row.as_deref(), Some("access-b"));
    let (outcome, row) = refreshed(true, Some(login("sibling", "refresh-a"))).await;
    assert_eq!(outcome.expect("the same login"), "minted");
    assert_eq!(row, minted);
    let (outcome, row) = refreshed(true, None).await;
    assert_eq!(outcome.expect("the token serves the request"), "minted");
    assert_eq!(row, None, "a row nobody could read is not written");

    for stored_meanwhile in [Some(login("access-b", "refresh-b")), None] {
        let (outcome, row) = refreshed(false, stored_meanwhile).await;
        assert_eq!(outcome.expect("held to none"), "minted");
        assert_eq!(row, minted);
    }
}

/// An issuer that omits `expires_in` is not promising the token is eternal. With `None` read as
/// "valid forever" the refresh path is never entered, so the credential 401s on every request
/// for the life of the process with nothing naming why.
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
/// A refresh that states a lifetime is believed: the token expires that long after the refresh, and
/// the assumed hour is for one that states none.
#[test]
fn a_refresh_s_stated_lifetime_is_believed() {
    let now = 1_700_000_000_000;
    assert_eq!(refreshed_expiry(now, Some(120)), now + 120_000);
    assert_eq!(refreshed_expiry(now, Some(86_400)), now + 86_400_000);
    assert_eq!(refreshed_expiry(now, None), oauth_assumed_expiry(now));
}

/// And "due" has to stay a one-shot.
///
/// Handed straight back out of a refresh whose issuer stated no expiry, `None` makes the token
/// due again the instant it arrives, so every request re-enters the slow path -- credential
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

/// A refresh that asks under each of `scopes` in turn, against `endpoint`. The request is a
/// stand-in for a backend's: it says nothing but the scope it was handed, `null` for none.
async fn refresh_with(
    endpoint: &testing::ScriptedEndpoint,
    scopes: &[Option<&str>],
) -> Result<serde_json::Value> {
    let scopes: Vec<Option<String>> = scopes
        .iter()
        .map(|scope| scope.map(str::to_string))
        .collect();
    let client = reqwest::Client::new();
    exchange_refresh_token(RefreshExchange {
        request: |scope: Option<&str>| {
            client
                .post(endpoint.token_url())
                .json(&serde_json::json!({ "scope": scope }))
        },
        scopes: &scopes,
        account: "work",
        context: "OAuth token refresh",
    })
    .await
}

/// An issuer that refuses the scope a refresh names is asked again under the next, which may be
/// no scope at all. Read from both shapes the official client reads the refusal from.
#[tokio::test]
async fn a_refused_scope_is_asked_for_again_as_the_next() {
    for (refusal, next, asked) in [
        (
            r#"{"error":"invalid_scope","error_description":"no such scope"}"#,
            Some("narrow"),
            r#"{"scope":"narrow"}"#,
        ),
        (
            r#"{"error":{"type":"invalid_scope","message":"no such scope"}}"#,
            None,
            r#"{"scope":null}"#,
        ),
    ] {
        let endpoint = testing::ScriptedEndpoint::answering(&[
            ("400 Bad Request", refusal),
            ("200 OK", r#"{"access_token":"fresh"}"#),
        ])
        .await;

        let answer = refresh_with(&endpoint, &[Some("wide narrow"), next])
            .await
            .expect("the second request is granted");

        assert_eq!(answer["access_token"], "fresh");
        assert_eq!(endpoint.bodies(), [r#"{"scope":"wide narrow"}"#, asked]);
    }
}

/// A refusal stands, as the login to redo it is everywhere else, when there is nothing left to
/// ask: no other scope was given, the last was refused too, or the refusal is of something other
/// than the scope, which no other scope answers.
#[tokio::test]
async fn a_refusal_stands_when_no_other_scope_answers_it() {
    let refused_scope = ("400 Bad Request", r#"{"error":"invalid_scope"}"#);
    let refused_grant = ("400 Bad Request", r#"{"error":"invalid_grant"}"#);
    let unavailable = ("503 Service Unavailable", r#"{"error":"invalid_scope"}"#);
    let one: &[Option<&str>] = &[Some("wide narrow")];
    let two: &[Option<&str>] = &[Some("wide narrow"), Some("narrow")];
    for (answers, scopes, requests, spent) in [
        (vec![refused_scope], one, 1, true),
        (vec![refused_scope, refused_scope], two, 2, true),
        (vec![refused_grant], two, 1, true),
        (vec![unavailable], two, 1, false),
    ] {
        let endpoint = testing::ScriptedEndpoint::answering(&answers).await;

        let error = refresh_with(&endpoint, scopes)
            .await
            .expect_err("nothing was granted");

        assert_eq!(
            matches!(error, MekaError::AccountLoginSpent { .. }),
            spent,
            "{answers:?} under {scopes:?}: {error}"
        );
        assert_eq!(
            endpoint.requests().len(),
            requests,
            "{answers:?} under {scopes:?}"
        );
    }
}

/// A refresh that asks twice spends one `REFRESH_TIMEOUT` between its two requests. Another
/// process waits that long, and a write, for the credential's lock before it spends the same
/// refresh token itself, so a second request with a bound of its own would outlast that wait and
/// the waiter's turn would end on a rejected grant while this refresh stores a live one.
#[tokio::test]
async fn a_refresh_that_asks_twice_is_bounded_as_one() {
    let first_answer_takes = std::time::Duration::from_millis(500);
    let endpoint = testing::SilentEndpoint::after_taking(
        first_answer_takes,
        "400 Bad Request",
        r#"{"error":"invalid_scope"}"#,
    )
    .await;
    let token_url = format!("{}/token", endpoint.base_url);
    let client = reqwest::Client::new();
    let scopes = [Some("wide narrow".to_string()), None];
    let started = std::sync::Mutex::new(None);

    let refused = endpoint
        .outcome_of(async {
            *started.lock().expect("lock") = Some(tokio::time::Instant::now());
            exchange_refresh_token::<serde_json::Value, _>(RefreshExchange {
                request: |scope: Option<&str>| {
                    client
                        .post(&token_url)
                        .json(&serde_json::json!({ "scope": scope }))
                },
                scopes: &scopes,
                account: "work",
                context: "OAuth token refresh",
            })
            .await
        })
        .await
        .expect_err("the second request is never answered");
    let took = started
        .lock()
        .expect("lock")
        .expect("the refresh started")
        .elapsed();

    assert!(
        matches!(refused, MekaError::RetryableProvider { .. }),
        "{refused}"
    );
    assert!(
        took < meka_base::oauth::REFRESH_TIMEOUT + first_answer_takes / 2,
        "the second request was given a bound of its own: the refresh took {took:?}"
    );
}
