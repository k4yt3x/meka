/// The regression the whole feature exists for, at the one door every turn-running site goes
/// through: a session that named a profile keeps it, whatever the process default now is.
#[tokio::test]
async fn a_recorded_binding_beats_the_process_default() {
    let manager = meka_store::Store::for_test().await;
    let id = manager
        .create_session(None, "openaiprof".to_string())
        .await
        .expect("create");

    let resolved = crate::resolve_session_profile(&manager, Ok("claudeprof"), Some(id))
        .await
        .expect("resolves");

    assert_eq!(resolved, "openaiprof");
}

/// A fallback carries the session without resizing it: the window a session gauges against
/// stays its own profile's while a fallback serves, and follows a repin.
#[test]
fn serving_a_fallback_keeps_the_session_s_window() {
    let profile = |name: &str, window: u64| crate::ResolvedProfile {
        provider: std::sync::Arc::new(super::Unbound),
        profile: name.to_string(),
        context_window: window,
        vision: true,
        max_output_tokens: None,
    };
    let cell = super::PublishedProfile::detached(&profile("main", 1_000));
    cell.serve(&profile("backup", 5_000));
    assert_eq!(cell.current().profile, "backup");
    assert_eq!(cell.context_window(), 1_000);
    cell.restore();
    assert_eq!(cell.context_window(), 1_000);
    cell.store(&profile("other", 3_000));
    assert_eq!(cell.context_window(), 3_000);
}

/// A rename reaches the name a cell holds, the session's own and a fallback serving in its
/// place, and keeps the provider it was built with, since a rename changes no setting.
#[test]
fn a_rename_reaches_every_name_a_cell_holds_and_keeps_its_provider() {
    let profile = |name: &str| crate::ResolvedProfile {
        provider: std::sync::Arc::new(super::Unbound),
        profile: name.to_string(),
        context_window: 1_000,
        vision: true,
        max_output_tokens: None,
    };
    let cell = super::PublishedProfile::detached(&profile("main"));
    let provider = std::sync::Arc::clone(&cell.named().provider);
    cell.serve(&profile("backup"));
    cell.rename_profile("main", "prime");
    cell.rename_profile("backup", "reserve");
    cell.rename_profile("elsewhere", "nowhere");
    assert_eq!(cell.named().profile, "prime");
    assert_eq!(cell.current().profile, "reserve");
    assert!(std::sync::Arc::ptr_eq(&cell.named().provider, &provider));
}

/// A session that does not exist yet is the only case the configured default answers.
#[tokio::test]
async fn a_session_that_does_not_exist_yet_takes_the_default() {
    let manager = meka_store::Store::for_test().await;

    let resolved = crate::resolve_session_profile(&manager, Ok("claudeprof"), None)
        .await
        .expect("resolves");

    assert_eq!(resolved, "claudeprof");
}

/// With nothing configured there is no profile to fall back to, and inventing one would be the
/// silent redirection this door exists to prevent.
#[tokio::test]
async fn no_configured_profile_is_an_error_rather_than_an_empty_one() {
    let manager = meka_store::Store::for_test().await;

    let error = crate::resolve_session_profile(
        &manager,
        Err("no profiles configured. Run `meka profile add <name>`."),
        None,
    )
    .await
    .expect_err("nothing to resolve to");

    assert!(
        error.to_string().contains("meka profile add"),
        "the refusal should say how to fix it: {error}"
    );
}

/// The reason travels: `validate()` raises no ambiguous default for a resume, so a resume that
/// *does* fall through to needing one has to carry the message that says what to do rather
/// than a generic "nothing configured".
#[tokio::test]
async fn a_resume_that_needs_a_default_reports_why_there_is_none() {
    let manager = meka_store::Store::for_test().await;
    let ambiguous = "multiple profiles configured (personal, side); run \
                         `meka profile use <name>` to pick a default, or pass `--profile <name>`.";

    // `None` session id: `-c` on a store with nothing to resume lands here.
    let error = crate::resolve_session_profile(&manager, Err(ambiguous), None)
        .await
        .expect_err("no default to fall back to");

    let meka_base::error::MekaError::Config(message) = error else {
        panic!("a missing default is a configuration error: {error}");
    };
    assert_eq!(message, ambiguous);
}

/// The account views ask the account's own provider, built with no profile and no model: an
/// account no profile names answers, and a name no account is configured under is refused
/// naming the accounts.
#[tokio::test]
async fn an_account_resolves_its_own_provider_without_a_profile() {
    let store = meka_store::Store::for_test().await;
    store
        .token_store()
        .save_account_credential(
            "work",
            &meka_store::AuthCredential::ApiKey("sk-test".to_string()),
        )
        .await
        .expect("save");
    let registry = crate::ProviderRegistry::for_test_over(
        [("work".to_string(), meka_base::config::AccountConfig {
            backend: "anthropic-messages".to_string(),
            ..Default::default()
        })]
        .into_iter()
        .collect(),
        std::collections::BTreeMap::new(),
        store.token_store(),
    );
    let (provider, backend) = registry
        .resolve_account("work")
        .await
        .expect("the account's provider");
    assert_eq!(backend, crate::Backend::AnthropicMessages);
    assert!(
        provider.fetch_usage().await.expect("asked").is_none(),
        "an API-key account has no usage to report"
    );
    let Err(refused) = registry.resolve_account("nope").await else {
        panic!("a name no account is configured under must be refused");
    };
    let message = refused.to_string();
    assert!(
        message.contains("'nope'") && message.contains("work"),
        "the refusal names the accounts: {message}"
    );
}

/// A provider built from a catalog a write replaced while it was being built is not cached:
/// the write cleared the cache, and a build finishing after it must not fill it again with the
/// settings the write replaced, under a key that does not name them all. The next ask builds
/// from the catalog served.
#[tokio::test]
async fn a_build_that_spans_a_catalog_swap_is_not_cached() {
    let store = meka_store::Store::for_test().await;
    store
        .token_store()
        .save_account_credential(
            "work",
            &meka_store::AuthCredential::ApiKey("sk-test".to_string()),
        )
        .await
        .expect("save");
    let file = |effort: &str| -> meka_base::config::ConfigFile {
        toml::from_str(&format!(
            "[accounts.work]\nbackend = \"anthropic-messages\"\n\n[profiles.p]\naccount = \
                 \"work\"\nmodel = \"m\"\neffort = \"{effort}\"\n"
        ))
        .expect("a config")
    };
    let registry = crate::ProviderRegistry::for_test_over(
        file("low").accounts,
        file("low").profiles,
        store.token_store(),
    );
    let stale = registry.catalog();
    registry.replace_catalog(&file("high"));
    assert!(
        registry
            .resolve_in(&stale, "p")
            .await
            .expect("resolved")
            .is_none(),
        "a build from the replaced catalog is not handed back as current"
    );
    assert!(meka_base::sync::lock(&registry.built).is_empty());
    let (_, settings) = registry.resolve("p").await.expect("resolved");
    assert_eq!(settings.effort.as_deref(), Some("high"));
    assert_eq!(meka_base::sync::lock(&registry.built).len(), 1);
}

/// A credential saved after a profile's provider was built, by a login in this process or in
/// another, reaches the next resolve: the cached provider was built from the row's earlier version
/// and is built again. A session resolves its profile at every turn's admission, so a resident one
/// presents the new key from its next turn; reused on the profile alone, it would present the old
/// key for as long as it lives.
#[tokio::test]
async fn a_resolve_after_a_saved_credential_answers_a_rebuilt_provider() {
    let store = meka_store::Store::for_test().await;
    let save = async |key: &str| {
        store
            .token_store()
            .save_account_credential("work", &meka_store::AuthCredential::ApiKey(key.to_string()))
            .await
            .expect("save");
    };
    save("sk-before").await;
    let file: meka_base::config::ConfigFile = toml::from_str(
        "[accounts.work]\nbackend = \"anthropic-messages\"\n\n[profiles.p]\naccount = \
         \"work\"\nmodel = \"m\"\n",
    )
    .expect("a config");
    let registry =
        crate::ProviderRegistry::for_test_over(file.accounts, file.profiles, store.token_store());
    let (built, _) = registry.resolve("p").await.expect("resolved");
    let (reused, _) = registry.resolve("p").await.expect("resolved");
    assert!(
        std::sync::Arc::ptr_eq(&built, &reused),
        "the premise: a credential that has not moved keeps the provider built from it"
    );

    save("sk-after").await;
    let (rebuilt, _) = registry.resolve("p").await.expect("resolved");
    assert!(
        !std::sync::Arc::ptr_eq(&built, &rebuilt),
        "a provider built from the credential before the save is not handed out after it"
    );
}

/// An endpoint on a free loopback port that hands back the body of the one request it takes,
/// then refuses it.
async fn one_request_endpoint() -> (u16, tokio::sync::oneshot::Receiver<String>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind an ephemeral port");
    let port = listener.local_addr().expect("the bound address").port();
    let (saw_body, body_seen) = tokio::sync::oneshot::channel::<String>();
    tokio::spawn(async move {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let mut request = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let read = match socket.read(&mut chunk).await {
                Ok(0) | Err(_) => return,
                Ok(read) => read,
            };
            request.extend_from_slice(&chunk[..read]);
            let Some(head_end) = request.windows(4).position(|window| window == b"\r\n\r\n") else {
                continue;
            };
            let length: usize = String::from_utf8_lossy(&request[..head_end])
                .split("\r\n")
                .filter_map(|line| line.split_once(':'))
                .find(|(name, _)| name.trim().eq_ignore_ascii_case("content-length"))
                .and_then(|(_, value)| value.trim().parse().ok())
                .unwrap_or(0);
            if request.len() >= head_end + 4 + length {
                let body = String::from_utf8_lossy(&request[head_end + 4..]).into_owned();
                if saw_body.send(body).is_err() {
                    return;
                }
                break;
            }
        }
        if socket
            .write_all(
                b"HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\n\
                      content-length: 2\r\nconnection: close\r\n\r\n{}",
            )
            .await
            .is_err()
        {
            return;
        }
        if socket.shutdown().await.is_err() {
            tracing::debug!("mock endpoint failed to shut its socket down cleanly");
        }
    });

    (port, body_seen)
}

/// The body profile `p` of `file` sends through a resolved provider, its credential saved
/// first.
async fn body_sent_for(
    file: &str,
    credential: meka_store::AuthCredential,
    body_seen: tokio::sync::oneshot::Receiver<String>,
) -> serde_json::Value {
    let store = meka_store::Store::for_test().await;
    store
        .token_store()
        .save_account_credential("work", &credential)
        .await
        .expect("save");
    let file: meka_base::config::ConfigFile = toml::from_str(file).expect("a config");
    let registry =
        crate::ProviderRegistry::for_test_over(file.accounts, file.profiles, store.token_store());
    let (provider, _) = registry.resolve("p").await.expect("resolved");
    let outcome = provider
        .complete(
            crate::CompletionRequest::new("", &[meka_base::conversation::Message::user("hi")], &[]),
            tokio_util::sync::CancellationToken::new(),
        )
        .await;
    assert!(outcome.is_err(), "the endpoint rejects the request");
    serde_json::from_str(&body_seen.await.expect("the request arrives")).expect("json")
}

/// A profile's `parameters` reach the request its resolved provider sends, from the parsed
/// file through the resolution and the builder to the body on a socket.
#[tokio::test]
async fn a_profile_s_parameters_reach_the_wire() {
    let (port, body_seen) = one_request_endpoint().await;
    let body = body_sent_for(
        &format!(
            "[accounts.work]\nbackend = \"openai-chat-completions\"\nbase_url = \
                 \"http://127.0.0.1:{port}/v1\"\n\n[profiles.p]\naccount = \"work\"\nmodel = \
                 \"m\"\n\n[profiles.p.parameters]\ntemperature = 0.3\n"
        ),
        meka_store::AuthCredential::ApiKey("sk-test".to_string()),
        body_seen,
    )
    .await;
    assert_eq!(body["temperature"], 0.3, "{body}");
}

/// A `chatgpt-subscription` profile's `cyber_access_program` reaches its request as Codex
/// sends it under `/daybreak`.
#[tokio::test]
async fn a_profile_s_cyber_access_program_reaches_the_wire() {
    let (port, body_seen) = one_request_endpoint().await;
    let body = body_sent_for(
        &format!(
            "[accounts.work]\nbackend = \"chatgpt-subscription\"\nbase_url = \
                 \"http://127.0.0.1:{port}\"\n\n[profiles.p]\naccount = \"work\"\nmodel = \
                 \"m\"\ncyber_access_program = \"daybreak_blue\"\n"
        ),
        meka_store::AuthCredential::OAuthToken {
            access_token: "access-test".to_string(),
            refresh_token: Some("refresh-test".to_string()),
            // A day ahead, so nothing is refreshed.
            expires_at: Some(crate::credential::now_epoch_millis() + 86_400_000),
            account_id: Some("workspace-test".to_string()),
        },
        body_seen,
    )
    .await;
    assert_eq!(
        body["access_programs"],
        serde_json::json!({"cyber": "daybreak_blue"}),
        "{body}"
    );
}

/// A served file's `[thinking].budget` and `[session].context_window` are the ones its
/// profiles resolve on: they complete the profiles, so the catalog carries them, and a
/// profile held to the file is never run on the values the process started with.
#[tokio::test]
async fn a_served_file_s_fallbacks_are_the_ones_its_profiles_resolve_on() {
    let store = meka_store::Store::for_test().await;
    let file: meka_base::config::ConfigFile = toml::from_str(
        "[accounts.work]\nbackend = \"anthropic-messages\"\n\n[profiles.p]\naccount = \
             \"work\"\nmodel = \"m\"\nthinking = \"budgeted\"\n\n[thinking]\nbudget = 4000\n\n\
             [session]\ncontext_window = 123456\n",
    )
    .expect("a config");
    let registry = crate::ProviderRegistry::for_test_over(
        file.accounts.clone(),
        file.profiles.clone(),
        store.token_store(),
    );
    registry.replace_catalog(&file);
    let settings = registry.settings("p").expect("the profile resolves");
    assert_eq!(settings.thinking_budget, 4_000);
    assert_eq!(settings.context_window, Some(123_456));
}
