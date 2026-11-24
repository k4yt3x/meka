use super::*;

/// A server is named by its URL in one canonical form, whatever the spelling of its scheme,
/// host, default port or trailing slash, and a token is presented to that name alone; a
/// bearer and a client secret anywhere on their origin, and never across one.
#[test]
fn a_credential_is_presented_where_it_was_given_and_nowhere_else() {
    use crate::store::McpCredentialKind::{Bearer, ClientSecret, OAuth};
    assert_eq!(
        canonical_endpoint(" HTTPS://Mcp.Example.com:443/mcp/#frag "),
        "https://mcp.example.com/mcp"
    );
    assert_eq!(
        canonical_endpoint("https://mcp.example.com/"),
        "https://mcp.example.com"
    );
    assert_eq!(
        canonical_endpoint("https://mcp.example.com/mcp?tenant=a"),
        "https://mcp.example.com/mcp?tenant=a"
    );
    let bound = canonical_endpoint("https://a.example/mcp");
    assert!(presentable(OAuth, &bound, "https://A.example/mcp/"));
    assert!(
        !presentable(OAuth, &bound, "https://a.example/other"),
        "a token's audience is the resource it was issued for"
    );
    for kind in [Bearer, ClientSecret] {
        assert!(presentable(kind, &bound, "https://a.example/other"));
        assert!(
            !presentable(kind, &bound, "https://b.example/mcp"),
            "{kind}"
        );
        assert!(!presentable(kind, &bound, "http://a.example/mcp"), "{kind}");
        assert!(
            !presentable(kind, "", "https://a.example/mcp"),
            "a credential bound to no server is presented to none"
        );
    }
    assert!(!presentable(OAuth, "", "https://a.example/mcp"));
}

/// A revocation reads the grant as rmcp stores it: the refresh token where there is one, the
/// access token otherwise, the issuer the grant records or else the origin it was stored for,
/// and the client secret a confidential client authenticates with, when it was stored for the
/// grant's own origin and so belongs to the client the grant was minted for.
#[tokio::test]
async fn a_revocation_reads_the_grant_as_rmcp_stores_it() {
    use crate::store::McpCredentialKind;
    let manager = crate::store::Store::for_test().await;
    let token_store = manager.token_store();
    let request = |revocation: Revocation| revocation.0;
    assert!(
        request(stored_revocation(&token_store, "docs").await.expect("read")).is_none(),
        "no grant, nothing to revoke"
    );

    token_store
        .save_mcp_credentials(
            "docs",
            McpCredentialKind::OAuth,
            r#"{"client_id":"stub-client","token_response":{"access_token":"at","token_type":"bearer","refresh_token":"rt"},"issuer":"https://auth.example"}"#,
            "https://docs.example/mcp",
        )
        .await
        .expect("seed");
    token_store
        .save_mcp_credentials(
            "docs",
            McpCredentialKind::ClientSecret,
            "cs",
            "https://docs.example/mcp",
        )
        .await
        .expect("seed");
    let revocation = request(stored_revocation(&token_store, "docs").await.expect("read"))
        .expect("a grant to revoke");
    assert_eq!(revocation.issuer, "https://auth.example");
    assert_eq!(revocation.token, "rt");
    assert_eq!(revocation.token_type_hint, "refresh_token");
    assert_eq!(revocation.client_id, "stub-client");
    assert_eq!(revocation.client_secret.as_deref(), Some("cs"));

    token_store
        .save_mcp_credentials(
            "fallback",
            McpCredentialKind::OAuth,
            r#"{"client_id":"c","token_response":{"access_token":"at","token_type":"bearer"}}"#,
            "https://fallback.example/mcp",
        )
        .await
        .expect("seed");
    token_store
        .save_mcp_credentials(
            "fallback",
            McpCredentialKind::ClientSecret,
            "for-another-provider",
            "https://other.example/mcp",
        )
        .await
        .expect("seed");
    let revocation = request(
        stored_revocation(&token_store, "fallback")
            .await
            .expect("read"),
    )
    .expect("a grant to revoke");
    assert_eq!(
        revocation.issuer, "https://fallback.example",
        "a discovery that found no metadata took the origin's endpoints"
    );
    assert_eq!(revocation.token, "at");
    assert_eq!(revocation.token_type_hint, "access_token");
    assert!(
        revocation.client_secret.is_none(),
        "a secret stored for another endpoint is another client's"
    );
}

/// An issuer's metadata is looked for where the MCP authorization spec says: RFC 8414's
/// well-known path and OpenID Connect Discovery's, inserted ahead of the issuer's own path, and
/// for an issuer with a path, OpenID Connect Discovery's appended to it.
#[test]
fn an_issuer_s_metadata_is_looked_for_where_the_specifications_put_it() {
    assert_eq!(metadata_candidates("https://auth.example/"), [
        "https://auth.example/.well-known/oauth-authorization-server",
        "https://auth.example/.well-known/openid-configuration",
    ]);
    assert_eq!(metadata_candidates("https://auth.example/tenant/one"), [
        "https://auth.example/.well-known/oauth-authorization-server/tenant/one",
        "https://auth.example/.well-known/openid-configuration/tenant/one",
        "https://auth.example/tenant/one/.well-known/openid-configuration",
    ]);
    assert!(metadata_candidates("not a url").is_empty());
}

/// A client's identity in HTTP Basic is encoded as RFC 6749 Appendix B has it, the form
/// encoding, which leaves `-`, `.`, `_` and `*` as they are and writes a space as `+`.
#[test]
fn basic_credentials_are_form_encoded() {
    assert_eq!(form_encoded("a-b_c.d*e"), "a-b_c.d*e");
    assert_eq!(form_encoded("a b:c%"), "a+b%3Ac%25");
}

/// Two URLs are one origin when a credential sent to either reaches the same host.
#[test]
fn same_origin_compares_who_receives_the_token() {
    assert!(
        same_origin("https://a.example/mcp", "https://a.example/"),
        "the issuer sits at the root and the endpoint under a path; comparing paths would \
             report a mismatch on every correctly configured server"
    );
    assert!(same_origin(
        "https://a.example",
        "https://a.example:443/mcp"
    ));
    assert!(
        !same_origin("https://a.example/mcp", "https://b.example/mcp"),
        "a different host is the whole point of reporting this"
    );
    assert!(
        !same_origin("https://a.example/mcp", "http://a.example/mcp"),
        "and so is a downgraded scheme"
    );
    assert!(
        !same_origin("https://a.example", "https://a.example:8443"),
        "a different port is a different server"
    );
    assert!(same_origin("not a url", "not a url"));
    assert!(
        !same_origin("not a url", "https://a.example"),
        "a URL is never the same origin as a string that is not one"
    );
}

/// A refresh holds the server's credential lock from rmcp's load to its save, so another
/// process's refresh of the same server waits rather than spending the same refresh token; a
/// different server's is not held up.
#[tokio::test]
async fn a_refresh_holds_the_server_s_credential_lock() {
    let store = crate::store::Store::for_test().await;
    let token_store = store.token_store();
    let adapter = SqliteCredentialStore {
        token_store: token_store.clone(),
        server_name: "docs".to_string(),
        endpoint: "https://docs.example/mcp".to_string(),
        last_read: std::sync::Arc::new(std::sync::Mutex::new(LastRead::Nothing)),
    };
    let guard = adapter
        .acquire_refresh_guard()
        .await
        .expect("guard")
        .expect("the lock is free");
    assert!(
        token_store
            .try_lock_mcp_credential("docs")
            .expect("ask")
            .is_none(),
        "another refresh of the server got in"
    );
    assert!(
        token_store
            .try_lock_mcp_credential("other")
            .expect("ask")
            .is_some()
    );
    drop(guard);
    assert!(
        token_store
            .try_lock_mcp_credential("docs")
            .expect("ask")
            .is_some()
    );
}

/// Losing one compare-and-swap must not turn every later write into an unconditional one.
///
/// The state after a lost swap must not be recorded as "nothing was read", which is also the
/// state the interactive authorization flow is in, and that state takes the blind-upsert arm.
/// So a process that lost a single race went back to overwriting the row for the rest of its
/// run, with every token it wrote descended from a credential another process had already
/// superseded. The invariant [`TokenStore::replace_mcp_credentials`] states -- that the stored
/// credential never moves backwards -- held only until the first race.
#[tokio::test]
async fn a_lost_swap_does_not_return_the_adapter_to_blind_writes() {
    let manager = crate::store::Store::for_test().await;
    let token_store = manager.token_store();
    // Built by deserializing rather than by a struct literal: `StoredCredentials` is
    // `#[non_exhaustive]`, so rmcp reserves the right to add a field and only its own crate may
    // name them all.
    let credentials = |client_id: &str| -> StoredCredentials {
        serde_json::from_value(serde_json::json!({ "client_id": client_id }))
            .expect("the shape rmcp stores")
    };
    let json = |client_id: &str| serde_json::to_string(&credentials(client_id)).expect("serialize");
    token_store
        .save_mcp_credentials(
            "docs",
            crate::store::McpCredentialKind::OAuth,
            &json("original"),
            "https://docs.example/mcp",
        )
        .await
        .expect("seed");

    let adapter = SqliteCredentialStore {
        token_store: token_store.clone(),
        server_name: "docs".to_string(),
        endpoint: "https://docs.example/mcp".to_string(),
        last_read: std::sync::Arc::new(std::sync::Mutex::new(LastRead::Nothing)),
    };
    adapter.load().await.expect("load").expect("seeded");

    // Another process re-authenticates while this adapter holds what it read.
    token_store
        .save_mcp_credentials(
            "docs",
            crate::store::McpCredentialKind::OAuth,
            &json("theirs"),
            "https://docs.example/mcp",
        )
        .await
        .expect("the other process writes");

    adapter
        .save(credentials("ours"))
        .await
        .expect("a lost swap is reported, not raised");
    assert_eq!(
        token_store
            .load_mcp_credentials("docs", crate::store::McpCredentialKind::OAuth)
            .await
            .expect("load")
            .map(|stored| stored.secret)
            .as_deref(),
        Some(json("theirs").as_str()),
        "the swap must lose"
    );

    // The next refresh in the same run. Its token descends from the same superseded
    // credential, so it is no more writable than the one that lost.
    adapter.save(credentials("ours-again")).await.expect("save");
    assert_eq!(
        token_store
            .load_mcp_credentials("docs", crate::store::McpCredentialKind::OAuth)
            .await
            .expect("load")
            .map(|stored| stored.secret)
            .as_deref(),
        Some(json("theirs").as_str()),
        "and every write after it must lose too, rather than reverting to a blind upsert"
    );
}

/// rmcp calls `clear` when the authorization server's issuer changes. That is a statement
/// about the tokens it holds, not about the client secret they were obtained with.
///
/// The secret was typed by the user and, since it stopped being a config key, Meka is its only
/// holder. Clearing every kind here would make an issuer migration at the provider silently
/// cost the user a credential that was never invalid, discovered only when the next login
/// fails for want of it.
#[tokio::test]
async fn the_adapter_clears_only_the_bundle_it_owns() {
    use crate::store::McpCredentialKind;

    let manager = crate::store::Store::for_test().await;
    let token_store = manager.token_store();
    for (kind, secret) in [
        (McpCredentialKind::ClientSecret, "cs-not-a-real-secret"),
        (McpCredentialKind::Bearer, "bearer-not-a-real-token"),
        (McpCredentialKind::OAuth, r#"{"client_id":"x"}"#),
    ] {
        token_store
            .save_mcp_credentials("docs", kind, secret, "https://docs.example/mcp")
            .await
            .expect("seed");
    }

    let adapter = SqliteCredentialStore {
        token_store: token_store.clone(),
        server_name: "docs".to_string(),
        endpoint: "https://docs.example/mcp".to_string(),
        last_read: std::sync::Arc::new(std::sync::Mutex::new(LastRead::Nothing)),
    };
    adapter.clear().await.expect("clear");

    assert!(
        token_store
            .load_mcp_credentials("docs", McpCredentialKind::OAuth)
            .await
            .expect("load")
            .is_none(),
        "the bundle bound to the old issuer must go"
    );
    assert_eq!(
        token_store
            .load_mcp_credentials("docs", McpCredentialKind::ClientSecret)
            .await
            .expect("load")
            .map(|stored| stored.secret)
            .as_deref(),
        Some("cs-not-a-real-secret"),
        "the client secret is not bound to an issuer and must survive"
    );
    assert_eq!(
        token_store
            .load_mcp_credentials("docs", McpCredentialKind::Bearer)
            .await
            .expect("load")
            .map(|stored| stored.secret)
            .as_deref(),
        Some("bearer-not-a-real-token"),
        "nor is a bearer this adapter never owned"
    );
}

/// The other half: a save that should land, does.
///
/// Both of the adapter's arms are exercised, because a `save` that quietly writes nothing is
/// invisible for the life of the process, which keeps using the token it holds in memory. The
/// user finds out at the next start, when the credential loaded is the one from before the
/// refresh, expired.
#[tokio::test]
async fn a_save_that_should_land_reaches_the_store() {
    let manager = crate::store::Store::for_test().await;
    let token_store = manager.token_store();
    let credentials = |client_id: &str| -> StoredCredentials {
        serde_json::from_value(serde_json::json!({ "client_id": client_id }))
            .expect("the shape rmcp stores")
    };
    let json = |client_id: &str| serde_json::to_string(&credentials(client_id)).expect("serialize");
    let stored = async || {
        token_store
            .load_mcp_credentials("docs", crate::store::McpCredentialKind::OAuth)
            .await
            .expect("load")
            .map(|stored| stored.secret)
    };

    let adapter = SqliteCredentialStore {
        token_store: token_store.clone(),
        server_name: "docs".to_string(),
        endpoint: "https://docs.example/mcp".to_string(),
        last_read: std::sync::Arc::new(std::sync::Mutex::new(LastRead::Nothing)),
    };

    // The blind-upsert arm: the interactive flow depositing a first bundle.
    adapter.save(credentials("first")).await.expect("save");
    assert_eq!(
        stored().await.as_deref(),
        Some(json("first").as_str()),
        "the first bundle must reach the store"
    );

    // The compare-and-swap arm: a refresh of what this adapter last read.
    adapter.load().await.expect("load").expect("just written");
    adapter.save(credentials("refreshed")).await.expect("save");
    assert_eq!(
        stored().await.as_deref(),
        Some(json("refreshed").as_str()),
        "an uncontended refresh must land"
    );
}

/// A client secret is asked whether it may be presented only by a flow that presents one: a
/// `client_credentials_jwt` server holding a secret stored for another endpoint goes on to
/// its own signing, and refuses over that, never over the secret it does not send.
#[tokio::test]
async fn a_jwt_client_is_not_held_to_a_secret_it_never_sends() {
    let store = crate::store::Store::for_test().await.token_store();
    store
        .save_mcp_credentials(
            "jwt",
            crate::store::McpCredentialKind::ClientSecret,
            "cs",
            "https://other.example/mcp",
        )
        .await
        .expect("seed");
    let auth = McpAuthConfig::ClientCredentialsJwt {
        client_id: "c".to_string(),
        signing_key_path: "/nonexistent/meka-test-signing-key.pem".to_string(),
        signing_algorithm: None,
        scopes: None,
    };
    let Err(error) = connect_http_with_oauth(
        "jwt",
        "https://a.example/mcp",
        &auth,
        rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig::with_uri(
            "https://a.example/mcp",
        ),
        Some(&store),
        None,
        MekaClientHandler::new("jwt".to_string(), crate::mcp::McpClientContext::new()),
    )
    .await
    else {
        panic!("a key that is not there cannot sign");
    };
    assert!(
        error.to_string().contains("signing key"),
        "refused over its own key, not the secret: {error}"
    );
}

/// The issuer an authorization response names (RFC 9207) is read off the callback whichever
/// way it arrives, for the exchange to check against the issuer it discovered, and its
/// absence is said as absence.
#[test]
fn a_callback_carries_the_issuer_it_names() {
    let request = "GET /callback?code=c&state=s&iss=https%3A%2F%2Fauth.example HTTP/1.1\r\n";
    let callback = parse_callback_query(request).expect("should parse");
    assert_eq!(callback.issuer.as_deref(), Some("https://auth.example"));
    let pasted = parse_pasted_callback(
        "http://127.0.0.1:1/callback?code=c&state=s&iss=https%3A%2F%2Fauth.example",
    )
    .expect("should parse");
    assert_eq!(pasted.issuer.as_deref(), Some("https://auth.example"));
    let without = parse_pasted_callback("code=c&state=s").expect("should parse");
    assert_eq!(without.issuer, None);
}

#[test]
fn parse_callback_query_valid() {
    let request = "GET /callback?code=abc123&state=xyz789 HTTP/1.1\r\nHost: localhost\r\n";
    let OAuthCallback { code, state, .. } = parse_callback_query(request).expect("should parse");
    assert_eq!(code, "abc123");
    assert_eq!(state, "xyz789");
}

#[test]
fn parse_callback_query_reversed_order() {
    let request = "GET /callback?state=xyz789&code=abc123 HTTP/1.1\r\n";
    let OAuthCallback { code, state, .. } = parse_callback_query(request).expect("should parse");
    assert_eq!(code, "abc123");
    assert_eq!(state, "xyz789");
}

#[test]
fn parse_callback_query_missing_code() {
    let request = "GET /callback?state=xyz789 HTTP/1.1\r\n";
    let err = parse_callback_query(request).expect_err("should fail");
    match err {
        CallbackParseError::Malformed(m) => assert!(m.contains("code")),
        other => panic!("expected Malformed, got {other:?}"),
    }
}

#[test]
fn parse_callback_query_missing_state() {
    let request = "GET /callback?code=abc123 HTTP/1.1\r\n";
    let err = parse_callback_query(request).expect_err("should fail");
    match err {
        CallbackParseError::Malformed(m) => assert!(m.contains("state")),
        other => panic!("expected Malformed, got {other:?}"),
    }
}

#[test]
fn parse_callback_query_no_query_string() {
    let request = "GET /callback HTTP/1.1\r\n";
    let err = parse_callback_query(request).expect_err("should fail");
    match err {
        CallbackParseError::Malformed(_) => {}
        other => panic!("expected Malformed, got {other:?}"),
    }
}

#[test]
fn parse_callback_query_ignores_favicon() {
    let request = "GET /favicon.ico HTTP/1.1\r\n";
    let err = parse_callback_query(request).expect_err("should fail");
    assert!(matches!(err, CallbackParseError::NotCallbackPath));
}

#[test]
fn parse_callback_query_ignores_root() {
    let request = "GET / HTTP/1.1\r\n";
    let err = parse_callback_query(request).expect_err("should fail");
    assert!(matches!(err, CallbackParseError::NotCallbackPath));
}

#[test]
fn parse_callback_query_url_decodes_state() {
    let request = "GET /callback?code=abc&state=xyz%3D%3D HTTP/1.1\r\n";
    let OAuthCallback { code, state, .. } = parse_callback_query(request).expect("should parse");
    assert_eq!(code, "abc");
    assert_eq!(state, "xyz==");
}

#[test]
fn parse_callback_query_rejects_invalid_utf8_state() {
    // %FF and %FE are invalid as UTF-8; lossy decoding would silently turn them into U+FFFD,
    // which can let a tampered `state` parameter match a stored one despite differing bytes.
    // Strict mode rejects.
    let request = "GET /callback?code=abc&state=%FF%FE HTTP/1.1\r\n";
    let err = parse_callback_query(request).expect_err("non-utf8 state must be rejected");
    match err {
        CallbackParseError::Malformed(m) => {
            assert!(
                m.contains("not valid UTF-8"),
                "unexpected error message: {m}"
            );
        }
        other => panic!("expected Malformed, got {other:?}"),
    }
}

#[test]
fn parse_callback_query_surfaces_oauth_error() {
    let request = "GET /callback?error=access_denied HTTP/1.1\r\n";
    let err = parse_callback_query(request).expect_err("should fail");
    match err {
        CallbackParseError::Malformed(m) => {
            assert!(m.contains("access_denied"));
        }
        other => panic!("expected Malformed with error, got {other:?}"),
    }
}

#[test]
fn extract_revocation_endpoint_returns_string() {
    let body = br#"{"revocation_endpoint":"https://auth.example.com/revoke","other":"x"}"#;
    assert_eq!(
        extract_revocation_endpoint(body, 1024),
        Some("https://auth.example.com/revoke".to_string())
    );
}

#[test]
fn extract_revocation_endpoint_rejects_oversize_body() {
    let body = br#"{"revocation_endpoint":"https://auth.example.com/revoke"}"#;
    assert!(extract_revocation_endpoint(body, 8).is_none());
}

#[test]
fn extract_revocation_endpoint_returns_none_without_field() {
    let body = br#"{"issuer":"https://auth.example.com"}"#;
    assert!(extract_revocation_endpoint(body, 1024).is_none());
}

#[test]
fn extract_revocation_endpoint_rejects_malformed_json() {
    assert!(extract_revocation_endpoint(b"not json", 1024).is_none());
}

#[test]
fn validate_revocation_endpoint_accepts_same_origin() {
    validate_revocation_endpoint_origin(
        "https://auth.example.com",
        "https://auth.example.com/revoke",
    )
    .expect("same host should pass");
}

#[test]
fn validate_revocation_endpoint_accepts_same_origin_with_path() {
    validate_revocation_endpoint_origin(
        "https://auth.example.com/realms/r",
        "https://auth.example.com/realms/r/protocol/openid-connect/revoke",
    )
    .expect("subpath on same host should pass");
}

#[test]
fn validate_revocation_endpoint_rejects_different_host() {
    let err = validate_revocation_endpoint_origin(
        "https://auth.example.com",
        "https://attacker.com/steal",
    )
    .expect_err("cross-host should be rejected");
    assert!(err.contains("different origin"));
}

#[test]
fn validate_revocation_endpoint_rejects_http_to_https_downgrade() {
    let err = validate_revocation_endpoint_origin(
        "https://auth.example.com",
        "http://auth.example.com/revoke",
    )
    .expect_err("scheme change should be rejected");
    assert!(err.contains("different origin"));
}

#[test]
fn validate_revocation_endpoint_rejects_different_port() {
    let err = validate_revocation_endpoint_origin(
        "https://auth.example.com",
        "https://auth.example.com:8443/revoke",
    )
    .expect_err("port change should be rejected");
    assert!(err.contains("different origin"));
}

#[cfg(unix)]
#[test]
fn require_private_key_permissions_rejects_world_readable() {
    use std::{io::Write, os::unix::fs::PermissionsExt};
    let dir = tempfile::tempdir().expect("tempdir");
    let key_path = dir.path().join("key.pem");
    let mut f = std::fs::File::create(&key_path).expect("create key");
    f.write_all(b"---BEGIN---").expect("write");
    drop(f);
    // 0644: readable by other users.
    std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o644))
        .expect("chmod 0644");
    let file = std::fs::File::open(&key_path).expect("open key");
    let err =
        require_private_key_permissions_on_fd("srv", key_path.to_str().expect("utf-8 path"), &file)
            .expect_err("loose permissions must be rejected");
    let message = format!("{err}");
    assert!(
        message.contains("0600") || message.contains("permissions"),
        "unexpected error: {message}"
    );
}

#[cfg(unix)]
#[test]
fn require_private_key_permissions_accepts_0600() {
    use std::{io::Write, os::unix::fs::PermissionsExt};
    let dir = tempfile::tempdir().expect("tempdir");
    let key_path = dir.path().join("key.pem");
    let mut f = std::fs::File::create(&key_path).expect("create key");
    f.write_all(b"---BEGIN---").expect("write");
    drop(f);
    std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600))
        .expect("chmod 0600");
    let file = std::fs::File::open(&key_path).expect("open key");
    require_private_key_permissions_on_fd("srv", key_path.to_str().expect("utf-8 path"), &file)
        .expect("0600 must pass");
}

#[cfg(unix)]
#[test]
fn require_private_key_permissions_reports_missing_file() {
    // Missing file errors at `File::open` rather than inside the permissions check; assert the
    // open-side error message matches the user-facing wording in
    // `authenticate_client_credentials_jwt`.
    let err = std::fs::File::open("/nonexistent/key.pem").expect_err("missing file must error");
    let message = format!("{err}");
    assert!(message.contains("No such file") || message.contains("not found"));
}

#[test]
fn validate_revocation_endpoint_rejects_malformed_urls() {
    assert!(
        validate_revocation_endpoint_origin("not-a-url", "https://auth.example.com/revoke")
            .is_err()
    );
    assert!(
        validate_revocation_endpoint_origin("https://auth.example.com", "also-not-a-url").is_err()
    );
}

#[test]
fn parse_callback_query_sanitizes_oauth_error() {
    // A malicious authorization server includes an ANSI escape and an RTL override in its
    // `error` parameter. The resulting error message must not carry those codepoints to the
    // terminal.
    let request = "GET /callback?error=bad%1B%5B2Jstuff%E2%80%AErtl HTTP/1.1\r\n";
    let err = parse_callback_query(request).expect_err("should fail");
    match err {
        CallbackParseError::Malformed(m) => {
            assert!(!m.contains('\u{001B}'), "ANSI escape leaked: {m:?}");
            assert!(!m.contains('\u{202E}'), "RTL override leaked: {m:?}");
            assert!(m.contains("bad"));
            assert!(m.contains("stuff"));
            assert!(m.contains("rtl"));
        }
        other => panic!("expected Malformed with error, got {other:?}"),
    }
}

#[test]
fn classify_probe_open_on_2xx() {
    assert_eq!(classify_probe_response(200, None), McpAuthProbe::Open);
    assert_eq!(classify_probe_response(204, None), McpAuthProbe::Open);
    assert_eq!(
        classify_probe_response(200, Some("Bearer realm=\"x\"")),
        McpAuthProbe::Open,
        "2xx always wins over any WWW-Authenticate header"
    );
}

#[test]
fn classify_probe_auth_required_with_resource_metadata() {
    // What Notion-style MCP servers actually emit.
    let header = r#"Bearer realm="mcp", resource_metadata="https://mcp.notion.com/.well-known/oauth-protected-resource""#;
    assert_eq!(
        classify_probe_response(401, Some(header)),
        McpAuthProbe::AuthRequired {
            resource_metadata: Some(
                "https://mcp.notion.com/.well-known/oauth-protected-resource".to_string()
            ),
        }
    );
}

#[test]
fn classify_probe_auth_required_without_resource_metadata() {
    assert_eq!(
        classify_probe_response(401, Some("Bearer realm=\"mcp\"")),
        McpAuthProbe::AuthRequired {
            resource_metadata: None,
        }
    );
}

#[test]
fn classify_probe_auth_required_bare_bearer() {
    // Some servers emit just `Bearer` with no parameters.
    assert_eq!(
        classify_probe_response(401, Some("Bearer")),
        McpAuthProbe::AuthRequired {
            resource_metadata: None,
        }
    );
}

#[test]
fn classify_probe_is_case_insensitive_on_scheme() {
    assert_eq!(
        classify_probe_response(401, Some("bearer realm=\"x\"")),
        McpAuthProbe::AuthRequired {
            resource_metadata: None,
        }
    );
}

#[test]
fn classify_probe_401_without_bearer_is_unexpected() {
    // A 401 with e.g. Basic / Digest auth is not MCP-spec compliant. Surface it as Unexpected
    // rather than pretending it's OAuth.
    assert_eq!(
        classify_probe_response(401, Some("Basic realm=\"x\"")),
        McpAuthProbe::Unexpected { status: 401 }
    );
    assert_eq!(
        classify_probe_response(401, None),
        McpAuthProbe::Unexpected { status: 401 }
    );
}

#[test]
fn classify_probe_403_with_bearer_is_auth_required() {
    // Some implementations return 403 for missing auth.
    assert_eq!(
        classify_probe_response(403, Some("Bearer realm=\"mcp\"")),
        McpAuthProbe::AuthRequired {
            resource_metadata: None,
        }
    );
}

#[test]
fn classify_probe_other_statuses_are_unexpected() {
    assert_eq!(
        classify_probe_response(405, None),
        McpAuthProbe::Unexpected { status: 405 }
    );
    assert_eq!(
        classify_probe_response(500, None),
        McpAuthProbe::Unexpected { status: 500 }
    );
}

#[test]
fn extract_bearer_param_handles_quoting_and_spacing() {
    let header = r#"Bearer realm="x",resource_metadata="https://y/z""#;
    assert_eq!(
        extract_bearer_param(header, "resource_metadata"),
        Some("https://y/z".to_string())
    );
    let unquoted = r#"Bearer realm=x, resource_metadata=https://y/z"#;
    assert_eq!(
        extract_bearer_param(unquoted, "resource_metadata"),
        Some("https://y/z".to_string())
    );
}

#[test]
fn extract_bearer_param_returns_none_when_missing() {
    assert_eq!(
        extract_bearer_param("Bearer realm=\"x\"", "resource_metadata"),
        None
    );
}

/// A form-encoded space arrives as a space, not a literal `+`.
///
/// A redirect query is `application/x-www-form-urlencoded`, where `+` is a space.
/// `percent_decode_str` does not know that, so a hand-rolled split returned the `+` verbatim
/// and the token exchange re-encoded it as `%2B` -- a failure the server reports opaquely and
/// nothing local explains. `form_urlencoded::parse` is the decoder that matches the encoder.
#[test]
fn callback_query_decodes_form_encoding_not_just_percent_escapes() {
    let OAuthCallback { code, state, .. } = parse_callback_query(
        "GET /callback?code=a+b&state=c%20d HTTP/1.1\r\nHost: localhost\r\n\r\n",
    )
    .expect("a well-formed callback");
    assert_eq!(code, "a b", "`+` is a space in a form-encoded query");
    assert_eq!(state, "c d", "and `%20` still is too");
}

/// Invalid UTF-8 in a callback parameter is refused rather than silently substituted.
///
/// `form_urlencoded::parse` yields a lossy `Cow`, so without this check a `state` carrying
/// invalid bytes would come back with U+FFFD in place of them and be compared against the
/// stored value as though it were what the server sent.
#[test]
fn callback_query_refuses_invalid_utf8_rather_than_substituting() {
    let result = parse_callback_query(
        "GET /callback?code=ok&state=%FF%FE HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    assert!(
        matches!(result, Err(CallbackParseError::Malformed(_))),
        "expected a malformed-parameter refusal, got {result:?}"
    );
}

/// A host has no one at a terminal, so a server with no stored credential is refused with the
/// command that does, rather than the connector printing a URL and reading stdin.
#[tokio::test]
async fn without_a_login_prompt_a_missing_credential_names_the_login_command() {
    let outcome = authenticate_oauth_authorization_code(
        OAuthLogin {
            server_name: "acme",
            url: "http://127.0.0.1:9/",
            client_id: None,
            client_secret: None,
            scopes: None,
            redirect_port: None,
        },
        None,
        None,
    )
    .await;
    let Err(error) = outcome else {
        panic!("nothing is stored and nobody can be asked, so this must be refused");
    };
    let message = error.to_string();
    assert!(
        message.contains("meka mcp login acme"),
        "the refusal must name the remedy: {message}"
    );
}

/// A scripted prompt: the lines it hands over in order, and every refusal it was told.
struct ScriptedPrompt {
    lines: std::sync::Mutex<std::collections::VecDeque<String>>,
    refusals: std::sync::Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl LoginPrompt for ScriptedPrompt {
    fn authorize_at(&self, _url: &str) {}

    fn awaiting(&self, _completion: Completion) {}

    fn accepts_paste(&self) -> bool {
        true
    }

    async fn read_pasted_line(&self) -> std::result::Result<Option<String>, String> {
        Ok(self.lines.lock().unwrap().pop_front())
    }

    fn paste_refused(&self, reason: &str) {
        self.refusals.lock().unwrap().push(reason.to_string());
    }
}

/// A paste the flow cannot read, and one carrying another login's state, are each refused
/// through the prompt and read past, so the line that carries this login's code is the one
/// exchanged; a mistyped line spends nothing.
#[tokio::test]
async fn a_pasted_callback_is_refused_and_read_again_until_it_is_this_login_s() {
    let prompt = ScriptedPrompt {
        lines: std::sync::Mutex::new(
            [
                "nonsense",
                "http://127.0.0.1:1/callback?code=a&state=theirs",
                "http://127.0.0.1:1/callback?code=b&state=ours",
            ]
            .into_iter()
            .map(str::to_string)
            .collect(),
        ),
        refusals: std::sync::Mutex::new(Vec::new()),
    };
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    let OAuthCallback { code, state, .. } = read_pasted_callback(&prompt, Some("ours"), deadline)
        .await
        .expect("the third line is this login's");
    assert_eq!((code.as_str(), state.as_str()), ("b", "ours"));
    assert_eq!(*prompt.refusals.lock().unwrap(), [
        "missing 'code' parameter in pasted URL",
        "OAuth state mismatch; refusing the callback",
    ]);
}

/// A server whose authorization endpoint is no web URL is refused before any prompt is
/// handed it: the terminal would print it to be opened, the screen would show it, and the
/// HTTP API would relay it to a client that opens it.
#[test]
fn an_authorization_url_that_is_no_web_url_reaches_no_prompt() {
    #[derive(Default)]
    struct Shown(std::sync::Mutex<Vec<String>>);

    #[async_trait::async_trait]
    impl LoginPrompt for Shown {
        fn authorize_at(&self, url: &str) {
            self.0.lock().unwrap().push(url.to_string());
        }

        fn awaiting(&self, _completion: Completion) {}

        fn accepts_paste(&self) -> bool {
            false
        }

        async fn read_pasted_line(&self) -> std::result::Result<Option<String>, String> {
            Ok(None)
        }

        fn paste_refused(&self, _reason: &str) {}
    }

    let prompt = Shown::default();
    for refused in ["file:///etc/passwd", "vscode://authorize?state=s"] {
        let error = present_authorization_url("acme", refused, &prompt)
            .expect_err("no browser is sent there");
        assert!(error.to_string().contains("acme"), "{error}");
    }
    assert!(prompt.0.lock().unwrap().is_empty(), "nothing was shown");
    let shown = present_authorization_url("acme", "https://idp.test/authorize?state=s", &prompt)
        .expect("a web URL");
    assert_eq!(*prompt.0.lock().unwrap(), [shown]);
}

/// The `state` the authorization URL carries is the one a callback must bring back.
#[test]
fn the_authorization_url_names_the_state_a_callback_must_carry() {
    assert_eq!(
        state_in_authorization_url(
            "http://127.0.0.1:1/authorize?response_type=code&state=s-1&redirect_uri=x"
        )
        .as_deref(),
        Some("s-1")
    );
    assert_eq!(state_in_authorization_url("not a url"), None);
}

#[test]
fn parse_pasted_callback_accepts_full_url() {
    // Exact shape returned by Notion after the user authorizes.
    let input = "http://127.0.0.1:46437/callback?code=1d5d872b-594c-8153-a5e0-0002d8f4be0f%3AGEE3YdaPJhHZpMMa%3AjZ2YV0BC0TYheYBtoSB16LmRDTgIZ6zM&state=82Nw67m4su5AeMSfCFcXAw";
    let OAuthCallback { code, state, .. } = parse_pasted_callback(input).expect("should parse");
    // Percent-encoded colons in the code must be decoded.
    assert_eq!(
        code,
        "1d5d872b-594c-8153-a5e0-0002d8f4be0f:GEE3YdaPJhHZpMMa:jZ2YV0BC0TYheYBtoSB16LmRDTgIZ6zM"
    );
    assert_eq!(state, "82Nw67m4su5AeMSfCFcXAw");
}

/// A redirect query is form-encoded, so `+` is a space. Decoded as a literal `+`, a code that
/// carried one failed the token exchange on the paste path alone; the listener path had the
/// right decoder all along.
#[test]
fn parse_pasted_callback_decodes_form_encoding_like_the_listener() {
    let OAuthCallback { code, state, .. } =
        parse_pasted_callback("http://127.0.0.1:1/callback?code=a+b%2Bc&state=s+t")
            .expect("should parse");
    assert_eq!(code, "a b+c");
    assert_eq!(state, "s t");
}

#[test]
fn parse_pasted_callback_accepts_query_only() {
    let OAuthCallback { code, state, .. } =
        parse_pasted_callback("code=abc&state=xyz").expect("should parse");
    assert_eq!(code, "abc");
    assert_eq!(state, "xyz");
}

#[test]
fn parse_pasted_callback_trims_whitespace_and_fragment() {
    let OAuthCallback { code, state, .. } =
        parse_pasted_callback("   http://127.0.0.1:1/callback?code=a&state=b#fragment  \n")
            .expect("should parse");
    assert_eq!(code, "a");
    assert_eq!(state, "b");
}

#[test]
fn parse_pasted_callback_rejects_empty_input() {
    let err = parse_pasted_callback("   \n").expect_err("empty input should fail");
    assert!(err.contains("no callback URL"));
}

#[test]
fn parse_pasted_callback_surfaces_server_error_sanitized() {
    let input = "http://127.0.0.1:1/callback?error=bad%1B%5B2Jstuff%E2%80%AErtl&state=z";
    let err = parse_pasted_callback(input).expect_err("should surface error");
    assert!(!err.contains('\u{001B}'), "ANSI leaked: {err}");
    assert!(!err.contains('\u{202E}'), "RTL leaked: {err}");
    assert!(err.contains("bad"));
}

#[test]
fn parse_pasted_callback_missing_code() {
    let err = parse_pasted_callback("state=xyz").expect_err("should fail");
    assert!(err.contains("missing 'code'"));
}

#[test]
fn parse_pasted_callback_missing_state() {
    let err = parse_pasted_callback("code=abc").expect_err("should fail");
    assert!(err.contains("missing 'state'"));
}

#[test]
fn parse_jwt_signing_algorithm_defaults() {
    let alg = parse_jwt_signing_algorithm("test", None).expect("should parse");
    assert!(matches!(alg, rmcp::transport::JwtSigningAlgorithm::RS256));
}

#[test]
fn parse_jwt_signing_algorithm_all_values() {
    for name in &["RS256", "RS384", "RS512", "ES256", "ES384"] {
        assert!(parse_jwt_signing_algorithm("test", Some(name)).is_ok());
    }
}

#[test]
fn parse_jwt_signing_algorithm_invalid() {
    assert!(parse_jwt_signing_algorithm("test", Some("HS256")).is_err());
}
