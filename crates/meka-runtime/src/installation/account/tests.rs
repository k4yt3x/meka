use super::*;

/// A config Meka cannot read must never be treated as a config that is empty: `open_document`
/// hands its result to `write_file_atomic`, so "" here truncates the user's real file.
#[test]
fn open_document_refuses_an_unreadable_config() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("config.toml"), b"# caf\xe9\n").expect("write");
    let directories = meka_base::paths::Directories::new(Some(dir.path().to_path_buf()), None);
    let result = open_document(&directories);

    let error = match result {
        Ok(_) => panic!("an unreadable config must not parse as empty"),
        Err(error) => error,
    };
    assert!(
        error.to_string().contains("failed to read config"),
        "{error}"
    );
}

/// An absent file is the one case that legitimately starts from empty: `account add` on a
/// fresh install has no config.toml to read yet.
#[test]
fn open_document_starts_empty_when_there_is_no_config() {
    let dir = tempfile::tempdir().expect("tempdir");
    let directories = meka_base::paths::Directories::new(Some(dir.path().to_path_buf()), None);
    let result = open_document(&directories);

    let (_lock, _, document) = result.expect("a missing config is not an error");
    assert!(document.as_table().is_empty());
}

/// The write door refuses a tool-name cap a backend never reads, one too small for a cut name,
/// and one the file cannot hold, ahead of any write.
#[test]
fn a_tool_name_cap_is_refused_where_it_is_inert_too_small_or_too_large() {
    let settings = OAuthSettings::default();
    let refusal = |backend: &str, bytes: usize| {
        refuse_inert_account_keys(&NewAccount {
            name: "a",
            backend: backend.parse().expect("a backend"),
            base_url: None,
            settings: &settings,
            endpoint: EndpointSettings {
                max_tool_name_bytes: Some(bytes),
                ..EndpointSettings::default()
            },
        })
        .err()
        .map(|error| error.to_string())
    };
    assert_eq!(refusal("anthropic-messages", 64), None);
    let inert = refusal("claude-subscription", 64).expect("refused");
    assert!(
        inert.contains("never reads `max_tool_name_bytes`"),
        "{inert}"
    );
    let small = refusal("anthropic-messages", 8).expect("refused");
    assert!(small.contains("at least 16"), "{small}");
    let large = refusal("claude-subscription", usize::MAX).expect("refused");
    assert!(large.contains("holds at most"), "{large}");
}

/// A `base_url` the backend's request paths cannot be appended to is refused by the one check
/// the doors ask, ahead of a login: a shape the `chatgpt-subscription` paths do not reach, and on
/// either subscription anything its paths make no URL on, which the request a
/// `google-ai-subscription` login ends on would otherwise be the first to find. Every other
/// backend is asked nothing here, whatever its `base_url` says.
#[test]
fn a_base_url_the_backend_cannot_build_requests_on_is_refused() {
    let refusal = |backend: &str, base_url: &str| {
        refuse_an_unusable_base_url(backend.parse().expect("a backend"), Some(base_url))
            .err()
            .map(|error| error.to_string())
    };
    for unusable in [
        "127.0.0.1:8080",
        "localhost:8080",
        "ftp://gateway.example",
        "//gateway",
    ] {
        assert_eq!(
            refusal("google-ai-subscription", unusable),
            Some(format!(
                "`base_url` '{unusable}' is not a URL the google-ai-subscription backend can \
                 build requests on"
            )),
        );
    }
    for usable in [
        "http://127.0.0.1:8080",
        "https://gateway.example/cloud-code/",
    ] {
        assert_eq!(refusal("google-ai-subscription", usable), None, "{usable}");
    }
    let shape = refusal("chatgpt-subscription", "https://proxy.example/backend-api")
        .expect("a shape the paths do not reach");
    assert!(
        shape.contains("is not a shape the chatgpt-subscription backend accepts"),
        "{shape}"
    );
    assert_eq!(refusal("chatgpt-subscription", "https://chatgpt.com"), None);
    // One sentence for what is no URL, whichever backend's paths it was to carry.
    assert_eq!(
        refusal("chatgpt-subscription", "not a url"),
        Some(
            "`base_url` 'not a url' is not a URL the chatgpt-subscription backend can build \
             requests on"
                .to_string()
        ),
    );
    assert_eq!(refusal("openai-chat-completions", "127.0.0.1:8080"), None);
    assert!(
        refuse_an_unusable_base_url("google-ai-subscription".parse().expect("a backend"), None)
            .is_ok()
    );
}

/// Every login begins on that check, ahead of the URL the person would open: an account edited
/// by hand passes no add, and its login would spend the code before the request it ends on found
/// the `base_url` out.
#[test]
fn a_login_is_not_begun_on_a_base_url_the_backend_cannot_build_requests_on() {
    let terms = |backend: &str, base_url: &str| {
        LoginTerms::of(&config::AccountConfig {
            backend: backend.to_string(),
            base_url: Some(base_url.to_string()),
            ..config::AccountConfig::default()
        })
        .expect("a backend")
    };
    let refused = BrowserLogin::begin(&terms("google-ai-subscription", "127.0.0.1:8080"))
        .err()
        .expect("no login is begun");
    assert_eq!(
        refused.to_string(),
        "`base_url` '127.0.0.1:8080' is not a URL the google-ai-subscription backend can build \
         requests on"
    );
    let shape = BrowserLogin::begin(&terms(
        "chatgpt-subscription",
        "https://proxy.example/backend-api",
    ))
    .err()
    .expect("no login is begun");
    assert!(
        shape
            .to_string()
            .contains("is not a shape the chatgpt-subscription backend accepts"),
        "{shape}"
    );
    assert!(BrowserLogin::begin(&terms("google-ai-subscription", "http://127.0.0.1:8080")).is_ok());
    assert!(BrowserLogin::begin(&terms("claude-subscription", "127.0.0.1:8080")).is_ok());
}

/// The door that adds an account asks the check itself: an account added with no credential,
/// ahead of its login, passes no login to ask it. Refused, nothing is written.
#[tokio::test]
async fn an_account_is_not_added_on_a_base_url_the_backend_cannot_build_requests_on() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("config.toml"), "").expect("write config");
    let token_store = meka_store::Store::for_test().await.token_store();
    let directories = meka_base::paths::Directories::new(Some(dir.path().to_path_buf()), None);

    let error = add_account(
        &NewAccount {
            name: "g",
            backend: config::Backend::GoogleAiSubscription,
            base_url: Some("127.0.0.1:8080"),
            settings: &OAuthSettings::default(),
            endpoint: EndpointSettings::default(),
        },
        None,
        &token_store,
        &directories,
    )
    .await
    .expect_err("the account is refused");

    assert_eq!(
        error.to_string(),
        "`base_url` '127.0.0.1:8080' is not a URL the google-ai-subscription backend can build \
         requests on"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("config.toml")).expect("read back"),
        ""
    );
}

/// A login commits only while the account states the terms it began on: its backend, its client,
/// its token endpoint, and its `base_url`, where a `google-ai-subscription` login read the
/// account's project. Moved to another of any while the person was in the browser, the commit is
/// refused and stores nothing.
#[tokio::test]
async fn a_login_commits_only_on_the_terms_it_began_on() {
    let token_store = meka_store::Store::for_test().await.token_store();
    let credential = GivenCredential::Login(AuthCredential::OAuthToken {
        access_token: "access-test".to_string(),
        refresh_token: Some("refresh-test".to_string()),
        expires_at: None,
        account_id: None,
        scopes: None,
    });
    let stating = |settings: &str| -> config::ConfigFile {
        toml::from_str(&format!(
            "[accounts.g]\nbackend = \"google-ai-subscription\"\n{settings}"
        ))
        .expect("a config")
    };
    let began_on = "base_url = \"http://127.0.0.1:1\"\nclient_id = \"cid\"\n";
    let began = LoginTerms::of(&stating(began_on).accounts["g"]).expect("a backend");

    for moved in [
        "base_url = \"http://127.0.0.1:2\"\nclient_id = \"cid\"\n",
        "client_id = \"cid\"\n",
        "base_url = \"http://127.0.0.1:1\"\nclient_id = \"another\"\n",
        "base_url = \"http://127.0.0.1:1\"\nclient_id = \"cid\"\noauth_token_url = \
         \"http://127.0.0.1:1/token\"\n",
    ] {
        let error = commit_login(&stating(moved), "g", &began, &credential, &token_store)
            .await
            .expect_err("an account that moved is refused");
        assert_eq!(
            error.to_string(),
            "account 'g' changed while its login ran; log in again",
            "{moved}"
        );
        assert!(
            token_store
                .load_account_credential("g")
                .await
                .expect("the row")
                .is_none(),
            "{moved}"
        );
    }

    commit_login(&stating(began_on), "g", &began, &credential, &token_store)
        .await
        .expect("an account that stayed commits");
    assert!(
        token_store
            .load_account_credential("g")
            .await
            .expect("the row")
            .is_some()
    );
}

/// A long-lived token is taken where the backend's issuer mints one and nowhere else, by each
/// door that stores a credential: the add and the login. Taken, the row holds it as an access
/// token with nothing to refresh it and no expiry stated; refused, the refusal says a token was
/// given and nothing is written. A key a login is said to have minted is refused as a key is.
#[tokio::test]
async fn a_long_lived_token_is_stored_only_where_the_backend_takes_one() {
    let token = GivenCredential::Token("long-lived".to_string());
    for backend in config::Backend::ALL {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("config.toml"), "").expect("write config");
        let token_store = meka_store::Store::for_test().await.token_store();
        let directories = meka_base::paths::Directories::new(Some(dir.path().to_path_buf()), None);
        let stating: config::ConfigFile =
            toml::from_str(&format!("[accounts.held]\nbackend = \"{backend}\"\n"))
                .expect("a config");

        let added = add_account(
            &NewAccount {
                name: "new",
                backend,
                base_url: None,
                settings: &OAuthSettings::default(),
                endpoint: EndpointSettings::default(),
            },
            Some(&token),
            &token_store,
            &directories,
        )
        .await;
        let key_from_a_login = GivenCredential::Login(AuthCredential::ApiKey("key".to_string()));
        assert_eq!(
            store_credential(&stating, "held", &key_from_a_login, &token_store)
                .await
                .is_ok(),
            !backend.is_subscription(),
            "{backend}"
        );
        token_store
            .delete_account_credential("held")
            .await
            .expect("clear the row");
        let logged_in = store_credential(&stating, "held", &token, &token_store).await;

        let written = std::fs::read_to_string(dir.path().join("config.toml")).expect("read back");
        for (account, outcome) in [("new", added), ("held", logged_in)] {
            let stored = token_store
                .load_account_credential(account)
                .await
                .expect("the row");
            if backend == config::Backend::ClaudeSubscription {
                outcome.expect("a backend whose issuer mints one takes it");
                assert!(
                    matches!(
                        &stored,
                        Some(AuthCredential::OAuthToken {
                            access_token,
                            refresh_token: None,
                            expires_at: None,
                            account_id: None,
                            scopes: None,
                        }) if access_token == "long-lived"
                    ),
                    "{account}: {stored:?}"
                );
            } else {
                let refusal = outcome.expect_err("refused");
                assert!(
                    matches!(
                        &refusal,
                        meka_base::error::MekaError::AccountCredentialKind {
                            account: refused,
                            given: Some(AccountSecretKind::Token),
                            ..
                        } if refused == account
                    ),
                    "{backend}, {account}: {refusal:?}"
                );
                assert!(stored.is_none(), "{backend}, {account}: {stored:?}");
                assert_eq!(written, "", "{backend}");
            }
        }
    }
}

/// The credential table is keyed by account name and nothing prunes it, so a hand-deleted
/// `[accounts.<name>]` block leaves a live API key or refresh token behind. This diff is the
/// only thing that can name one.
#[tokio::test]
async fn orphaned_accounts_names_credentials_no_account_claims() {
    let store = meka_store::Store::for_test().await.token_store();
    for account in ["work", "archive"] {
        store
            .save_account_credential(account, &AuthCredential::ApiKey("key".to_string()))
            .await
            .expect("save");
    }

    // `personal` is configured but never logged in to: the `Authenticated` column's job, not
    // an orphan. The diff runs in one direction only.
    let config_file: config::ConfigFile = toml::from_str(
        "[accounts.work]\nbackend = \"anthropic-messages\"\n\
             [accounts.personal]\nbackend = \"openai-chat-completions\"\n",
    )
    .expect("parse config");

    let orphans = orphaned_accounts(&store, &config_file.accounts)
        .await
        .expect("diff credentials against accounts");
    assert_eq!(orphans, vec!["archive".to_string()]);
}

/// The refusal for a name neither side has tells the accounts configured from the credentials
/// no account claims, since this door takes a name of either kind.
#[tokio::test]
async fn an_unknown_account_is_refused_naming_each_kind_of_name_the_door_takes() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("config.toml"),
        "[accounts.work]\nbackend = \"anthropic-messages\"\n",
    )
    .expect("write config");
    let store = meka_store::Store::for_test().await.token_store();
    for account in ["work", "old"] {
        store
            .save_account_credential(account, &AuthCredential::ApiKey("key".to_string()))
            .await
            .expect("save");
    }
    let directories = meka_base::paths::Directories::new(Some(dir.path().to_path_buf()), None);
    let result = remove_account("nope", &store, &directories).await;
    let error = result.expect_err("an unknown name is refused");
    assert_eq!(
        error.to_string(),
        "no account named 'nope' (configured: work); stored credentials with no account: old"
    );
}

/// A prompt whose input has closed hands over nothing.
struct ClosedInput;

#[async_trait::async_trait]
impl meka_base::oauth::LoginPrompt for ClosedInput {
    fn authorize_at(&self, _url: &str) {}

    fn awaiting(&self, _completion: meka_base::oauth::Completion) {}

    fn accepts_paste(&self) -> bool {
        true
    }

    async fn read_pasted_line(&self) -> std::result::Result<Option<String>, String> {
        Ok(None)
    }

    fn paste_refused(&self, _reason: &str) {}
}

/// A closed input parks the paste wait while a listener may still answer the login, and ends
/// it when nothing else can.
#[tokio::test]
async fn a_closed_input_parks_the_paste_while_a_listener_may_answer() {
    let login = BrowserLogin {
        kind: CredentialKind::ChatGptLogin,
        authorization_url: String::new(),
        code_verifier: String::new(),
        state: "s".to_string(),
        url_carries_state: true,
        client_id: String::new(),
        token_url: String::new(),
        redirect_uri: String::new(),
        base_url: None,
    };
    let parked = tokio::time::timeout(
        std::time::Duration::from_millis(300),
        read_paste(&login, &ClosedInput, true),
    )
    .await;
    assert!(
        parked.is_err(),
        "with a listener the wait parks: {parked:?}"
    );
    let ended = read_paste(&login, &ClosedInput, false)
        .await
        .expect_err("without one it ends");
    assert_eq!(ended.to_string(), "nothing was pasted");
}

/// `remove` is the only path that deletes a credential, so requiring a configured account would
/// leave a hand-deleted account's secret unreachable from every surface Meka has.
#[tokio::test]
async fn remove_deletes_a_credential_whose_account_is_gone() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("config.toml"), "").expect("write config");
    let store = meka_store::Store::for_test().await.token_store();
    store
        .save_account_credential("work", &AuthCredential::ApiKey("key".to_string()))
        .await
        .expect("save");

    let directories = meka_base::paths::Directories::new(Some(dir.path().to_path_buf()), None);
    let result = remove_account("work", &store, &directories).await;
    result.expect("removing an orphaned credential succeeds");

    assert!(
        store
            .load_account_credential("work")
            .await
            .expect("load")
            .is_none(),
        "the stored credential must be gone"
    );
}

/// An account a profile still names is not removable: the profile could not run without it and
/// every session on the profile would refuse to resume. The refusal comes before the credential
/// is touched, so nothing has been logged out by the time the user reads it.
#[tokio::test]
async fn remove_is_refused_while_a_profile_names_the_account() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("config.toml"),
        "[accounts.work]\nbackend = \"anthropic-messages\"\n\n\
             [profiles.daily]\naccount = \"work\"\nmodel = \"m\"\n\n\
             [profiles.other]\naccount = \"elsewhere\"\nmodel = \"m\"\n",
    )
    .expect("write config");
    let store = meka_store::Store::for_test().await.token_store();
    store
        .save_account_credential("work", &AuthCredential::ApiKey("key".to_string()))
        .await
        .expect("save");

    let directories = meka_base::paths::Directories::new(Some(dir.path().to_path_buf()), None);
    let result = remove_account("work", &store, &directories).await;

    let error = match result {
        Ok(()) => panic!("an account in use must not be removed"),
        Err(error) => error.to_string(),
    };
    assert!(
        error.contains("profile(s) daily;"),
        "the refusal names exactly the profiles on this account: {error}"
    );
    assert!(
        store
            .load_account_credential("work")
            .await
            .expect("load")
            .is_some(),
        "a refused remove must not have logged the account out"
    );
    let contents = std::fs::read_to_string(dir.path().join("config.toml")).expect("read back");
    assert!(contents.contains("[accounts.work]"), "{contents}");
}

/// A rename moves the name everywhere it is recorded and nothing else: the table keeps its
/// place and the comment above it, every profile on the account follows, and the credential
/// moves with it, so no login is needed.
#[tokio::test]
async fn rename_moves_the_credential_and_every_profile_on_the_account() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("config.toml"),
        "# The work account.\n[accounts.work]\nbackend = \"anthropic-messages\"\n\n\
             [accounts.other]\nbackend = \"openai-responses\"\n\n\
             [profiles.daily]\naccount = \"work\" # bills work\nmodel = \"m\"\n\n\
             [profiles.side]\naccount = \"other\"\nmodel = \"m\"\n",
    )
    .expect("write config");
    let store = meka_store::Store::for_test().await.token_store();
    store
        .save_account_credential("work", &AuthCredential::ApiKey("key".to_string()))
        .await
        .expect("save");

    let directories = meka_base::paths::Directories::new(Some(dir.path().to_path_buf()), None);
    let result = rename_account("work", "corp", &store, &directories).await;
    result.expect("the rename succeeds");

    let contents = std::fs::read_to_string(dir.path().join("config.toml")).expect("read back");
    assert!(
        contents.contains("# The work account.\n[accounts.corp]\n"),
        "the table keeps its comment and its place: {contents}"
    );
    assert!(!contents.contains("[accounts.work]"), "{contents}");
    assert!(
        contents.find("[accounts.corp]") < contents.find("[accounts.other]"),
        "the tables keep their order: {contents}"
    );
    assert!(
        contents.contains("account = \"corp\" # bills work"),
        "the profile follows, its comment kept: {contents}"
    );
    assert!(
        contents.contains("account = \"other\""),
        "a profile on another account is untouched: {contents}"
    );
    assert!(
        store
            .load_account_credential("corp")
            .await
            .expect("load")
            .is_some(),
        "the credential moved with the account"
    );
    assert!(
        store
            .load_account_credential("work")
            .await
            .expect("load")
            .is_none(),
        "and nothing is left under the old name"
    );
}

/// Refused by name before anything moves: an account that does not exist, a name already in
/// use, or a leftover credential stored under the new name, which is a secret nobody
/// configured and must not be overwritten.
#[tokio::test]
async fn rename_refuses_an_unknown_account_a_taken_name_and_a_leftover_credential() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("config.toml"),
        "[accounts.work]\nbackend = \"anthropic-messages\"\n\n\
             [accounts.other]\nbackend = \"openai-responses\"\n",
    )
    .expect("write config");
    let store = meka_store::Store::for_test().await.token_store();
    for account in ["work", "stale"] {
        store
            .save_account_credential(account, &AuthCredential::ApiKey("key".to_string()))
            .await
            .expect("save");
    }

    let directories = meka_base::paths::Directories::new(Some(dir.path().to_path_buf()), None);
    let unknown = rename_account("nope", "fresh", &store, &directories).await;
    let taken = rename_account("work", "other", &store, &directories).await;
    let leftover = rename_account("work", "stale", &store, &directories).await;

    let message = |result: meka_base::error::Result<()>| match result {
        Ok(()) => panic!("the rename must be refused"),
        Err(error) => error.to_string(),
    };
    assert!(message(unknown).contains("no account named 'nope'"));
    assert!(message(taken).contains("an account named 'other' already exists"));
    assert_eq!(
        message(leftover),
        "'stale' has a stored credential left over from a removed account; clear it first \
             with `meka account remove stale`"
    );
    assert!(
        store
            .load_account_credential("work")
            .await
            .expect("load")
            .is_some(),
        "a refused rename moves nothing"
    );
    let contents = std::fs::read_to_string(dir.path().join("config.toml")).expect("read back");
    assert!(contents.contains("[accounts.work]"), "{contents}");
}

/// A refresh in flight owns the account's credential row for its duration; a rename that moved
/// the row under it would have the rotated token dropped and the spent one kept.
#[tokio::test]
async fn rename_is_refused_while_the_credential_is_being_refreshed() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("config.toml"),
        "[accounts.work]\nbackend = \"anthropic-messages\"\n",
    )
    .expect("write config");
    let store = meka_store::Store::for_test().await.token_store();
    store
        .save_account_credential("work", &AuthCredential::ApiKey("key".to_string()))
        .await
        .expect("save");
    let _refreshing = store
        .try_lock_account_credential("work")
        .expect("lock")
        .expect("nobody else holds it");

    let directories = meka_base::paths::Directories::new(Some(dir.path().to_path_buf()), None);
    let result = rename_account("work", "corp", &store, &directories).await;

    let error = match result {
        Ok(()) => panic!("a rename under a live refresh must be refused"),
        Err(error) => error.to_string(),
    };
    assert!(error.contains("refreshing its credential"), "{error}");
    assert!(
        store
            .load_account_credential("work")
            .await
            .expect("load")
            .is_some(),
        "nothing moved"
    );
    let contents = std::fs::read_to_string(dir.path().join("config.toml")).expect("read back");
    assert!(contents.contains("[accounts.work]"), "{contents}");
}

/// The credential moves first and comes back when the config write fails, so the two halves
/// agree again by the time the error is read.
#[cfg(unix)]
#[tokio::test]
async fn a_config_write_that_fails_moves_the_credential_back() {
    use std::os::unix::fs::PermissionsExt as _;

    // Root writes through a read-only directory, so there is nothing to observe there.
    // SAFETY: `geteuid` reads a process attribute and has no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    // The file is a link into a read-only directory: the atomic write follows the link and
    // creates its temporary file beside the target, which is where it fails. The config
    // directory itself stays writable, since the write re-modes a directory it owns.
    let dir = tempfile::tempdir().expect("tempdir");
    let managed = dir.path().join("managed");
    std::fs::create_dir(&managed).expect("managed dir");
    std::fs::write(
        managed.join("config.toml"),
        "[accounts.work]\nbackend = \"anthropic-messages\"\n",
    )
    .expect("write config");
    std::os::unix::fs::symlink(managed.join("config.toml"), dir.path().join("config.toml"))
        .expect("link");
    let store = meka_store::Store::for_test().await.token_store();
    store
        .save_account_credential("work", &AuthCredential::ApiKey("key".to_string()))
        .await
        .expect("save");
    std::fs::set_permissions(&managed, std::fs::Permissions::from_mode(0o555))
        .expect("read-only dir");

    let directories = meka_base::paths::Directories::new(Some(dir.path().to_path_buf()), None);
    let result = rename_account("work", "corp", &store, &directories).await;
    std::fs::set_permissions(&managed, std::fs::Permissions::from_mode(0o755))
        .expect("writable again");

    assert!(result.is_err(), "the config write must fail");
    assert!(
        store
            .load_account_credential("work")
            .await
            .expect("load")
            .is_some(),
        "the credential is back under the name the file still has"
    );
    assert!(
        store
            .load_account_credential("corp")
            .await
            .expect("load")
            .is_none()
    );
}

/// The locked write asks the referenced-by question again, of the file as it stands then.
///
/// `remove_account` probes under one guard and writes under another, with the credential
/// deletion awaited between them, so a `profile add` naming the account can land in the
/// window and the probe's answer is stale by the write. Only a refusal under the write's
/// own lock holds.
#[test]
fn the_locked_write_refuses_an_account_a_profile_has_since_named() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("config.toml"),
        "[accounts.work]\nbackend = \"anthropic-messages\"\n\n\
             [profiles.daily]\naccount = \"work\"\nmodel = \"m\"\n",
    )
    .expect("write config");

    let directories = meka_base::paths::Directories::new(Some(dir.path().to_path_buf()), None);
    let result = remove_account_under_lock("work", &directories);

    let error = match result {
        Ok(_) => panic!("an account a profile names must not be removed"),
        Err(error) => error.to_string(),
    };
    assert!(error.contains("profile(s) daily;"), "{error}");
    let contents = std::fs::read_to_string(dir.path().join("config.toml")).expect("read back");
    assert!(contents.contains("[accounts.work]"), "{contents}");
}

/// Without this, `account remove typo` would report `removed account 'typo'` and exit 0 having
/// done nothing at all.
#[tokio::test]
async fn remove_refuses_a_name_with_neither_account_nor_credential() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("config.toml"),
        "[accounts.work]\nbackend = \"anthropic-messages\"\n",
    )
    .expect("write config");
    let store = meka_store::Store::for_test().await.token_store();

    let directories = meka_base::paths::Directories::new(Some(dir.path().to_path_buf()), None);
    let result = remove_account("typo", &store, &directories).await;

    let error = match result {
        Ok(()) => panic!("removing a name that exists nowhere must fail"),
        Err(error) => error.to_string(),
    };
    assert!(
        error.contains("no account named 'typo'") && error.contains("work"),
        "the one unknown-name sentence, naming what is known: {error}"
    );
    // The untouched account is still there: a failed remove must not rewrite anything.
    let contents = std::fs::read_to_string(dir.path().join("config.toml")).expect("read back");
    assert!(contents.contains("[accounts.work]"), "{contents}");
}

/// The OAuth overrides reach the account, and only when given; the backend name always does.
#[test]
fn the_account_writer_records_what_was_chosen_and_nothing_else() {
    let mut bare = toml_edit::DocumentMut::new();
    upsert_account_document(&mut bare, &NewAccount {
        name: "work",
        backend: config::Backend::AnthropicMessages,
        base_url: None,
        settings: &OAuthSettings::default(),
        endpoint: EndpointSettings::default(),
    })
    .expect("upsert");
    let rendered = bare.to_string();
    for key in ["base_url", "oauth_token_url", "client_id", "device_id"] {
        assert!(!rendered.contains(key), "{key} written unasked: {rendered}");
    }

    let mut tuned = toml_edit::DocumentMut::new();
    upsert_account_document(&mut tuned, &NewAccount {
        name: "sub",
        backend: config::Backend::ClaudeSubscription,
        base_url: Some("https://proxy.invalid/v1"),
        settings: &OAuthSettings {
            oauth_token_url: Some("https://auth.invalid/token".to_string()),
            client_id: Some("my-client".to_string()),
        },
        endpoint: EndpointSettings::default(),
    })
    .expect("upsert");
    // Read back through the real parser, so a key written under the wrong name or type is
    // caught here rather than by `deny_unknown_fields` on the user's next run.
    let parsed: config::ConfigFile = toml::from_str(&tuned.to_string()).expect("parses");
    let account = parsed.accounts.get("sub").expect("the account");
    assert_eq!(account.backend, "claude-subscription");
    assert_eq!(
        account.base_url.as_deref(),
        Some("https://proxy.invalid/v1")
    );
    assert_eq!(
        account.oauth_token_url.as_deref(),
        Some("https://auth.invalid/token")
    );
    assert_eq!(account.client_id.as_deref(), Some("my-client"));
}

/// `accounts = { work = { … } }` is valid TOML that serde reads. Treating "not a header table"
/// as "absent" and overwriting would destroy it, so it is refused instead.
#[test]
fn adding_an_account_refuses_an_inline_accounts_table_rather_than_replacing_it() {
    let mut document = "accounts = { work = { backend = \"anthropic-messages\" } }\n"
        .parse::<toml_edit::DocumentMut>()
        .expect("parse");
    let error = upsert_account_document(&mut document, &NewAccount {
        name: "home",
        backend: config::Backend::OpenAiResponses,
        base_url: None,
        settings: &OAuthSettings::default(),
        endpoint: EndpointSettings::default(),
    })
    .expect_err("an inline `accounts` must be refused, not overwritten");
    assert!(
        error.to_string().contains("is not a section"),
        "the refusal must say what to do about it: {error}"
    );
    let config: config::ConfigFile =
        toml::from_str(&document.to_string()).expect("re-parse config");
    assert!(
        config.accounts.contains_key("work"),
        "the existing account must survive a refused add"
    );
    assert!(
        remove_account_document(&mut document, "work"),
        "removal reaches either spelling"
    );
    assert!(!remove_account_document(&mut document, "work"));
}

#[test]
fn token_response_extracts_account_uuid() {
    let json = serde_json::json!({
        "access_token": "at",
        "refresh_token": "rt",
        "expires_in": 3600,
        "account": { "uuid": "0f0e7b2c-1d3a-4b5c-8e9f-a1b2c3d4e5f6" },
    });
    let token: TokenResponse = serde_json::from_value(json).unwrap();
    assert_eq!(
        token.account.map(|account| account.uuid).as_deref(),
        Some("0f0e7b2c-1d3a-4b5c-8e9f-a1b2c3d4e5f6"),
    );
}

#[test]
fn token_response_without_account_is_none() {
    let json = serde_json::json!({
        "access_token": "at",
        "refresh_token": "rt",
        "expires_in": 3600,
    });
    let token: TokenResponse = serde_json::from_value(json).unwrap();
    assert!(token.account.is_none());
}

#[test]
fn build_authorize_url_contains_params() {
    let url = build_authorize_url("cid", "challenge", "state").unwrap();
    assert!(url.starts_with(AUTHORIZE_URL));
    // The scope set as Claude Code 2.1.357's long sign-in link lists it: the same names in the
    // same order.
    assert!(
        url.contains(
            "scope=org%3Acreate_api_key+user%3Aprofile+user%3Ainference+user%3Asessions%3Aclaude_code+user%3Amcp_servers+user%3Afile_upload+user%3Aplugins+user%3Aprivacy_consents%3Awrite+org%3Adesktop_config&"
        ),
        "{url}"
    );
    assert!(url.contains("client_id=cid"));
    assert!(url.contains("code_challenge=challenge"));
    assert!(url.contains("state=state"));
    assert!(url.contains("code_challenge_method=S256"));
}

/// The short sign-in link is the one Claude Code 2.1.357 printed in a sandboxed login, for the
/// challenge it printed it with: two base-64 digits, the high one first, with the bit of each
/// scope Meka asks for set and the bits of the two the table names between them clear.
#[test]
fn the_short_sign_in_link_is_the_one_claude_code_prints() {
    assert_eq!(
        build_short_authorize_url("sjPFWNH8ixNouYbbL3mHf9-mysulEtpTpLgg4o3bUh4"),
        "https://claude.ai/oauth/authorize?z-sjPFWNH8ixNouYbbL3mHf9-mysulEtpTpLgg4o3bUh4"
    );
}

/// A Claude login's paste is read as Claude Code reads one: the two halves of `code#state`, and
/// what a person pastes by mistake refused with what to paste, so it is never spent on the
/// exchange. Anything after a second `#` is no part of either half.
#[test]
fn a_claude_paste_is_the_code_and_the_state_or_refused_with_what_to_paste() {
    let login = BrowserLogin::begin(&terms_of(config::Backend::ClaudeSubscription))
        .expect("the login begins");
    for pasted in ["  abc#xyz \n", "abc#xyz#more"] {
        assert_eq!(
            login.parse_pasted(pasted).expect("both halves"),
            ("abc".to_string(), Some("xyz".to_string())),
            "{pasted}"
        );
    }
    const WEB: &str = "that is a web address, not the code; paste the code the sign-in page shows";
    const VERIFICATION: &str = "that looks like a verification code; enter it in the browser, \
                                then paste the code its last page shows";
    const PARTIAL: &str =
        "that is not the whole code; copy all of it, the '#' in the middle included";
    for (pasted, refusal) in [
        ("https://claude.ai/oauth/authorize?z-abc", WEB),
        ("HTTP://localhost:1455/callback?code=a#b", WEB),
        ("claude.ai/magic-link#token", WEB),
        ("1234", VERIFICATION),
        ("123 456", VERIFICATION),
        ("1234-5678-90", VERIFICATION),
        ("abc", PARTIAL),
        ("abc#", PARTIAL),
        ("#xyz", PARTIAL),
        ("123", PARTIAL),
        ("12345678901", PARTIAL),
    ] {
        assert_eq!(
            login.parse_pasted(pasted).expect_err("refused").to_string(),
            refusal,
            "{pasted}"
        );
    }
}

/// A login holds the state the browser brings back against its own wherever its link carried
/// one, which is every link but the short one. A Claude login opens that on Claude Code's own
/// client, whether the account states that client or leaves it out, and there the state
/// Anthropic's page shows beside the code is the server's own, so the code is taken under any. An
/// account with another `client_id` gets the long link, which carries the login's state.
#[test]
fn a_login_holds_a_state_against_its_own_wherever_its_link_carried_one() {
    let claude = config::Backend::ClaudeSubscription;
    for (backend, client_id, carries_state) in [
        (claude, None, false),
        (claude, Some(DEFAULT_CLAUDE_SUBSCRIPTION_CLIENT_ID), false),
        (claude, Some("cid-test"), true),
        (config::Backend::ChatGptSubscription, None, true),
        (config::Backend::GoogleAiSubscription, None, true),
    ] {
        let login = BrowserLogin::begin(
            &LoginTerms::of(&config::AccountConfig {
                backend: backend.name().to_string(),
                client_id: client_id.map(str::to_string),
                ..config::AccountConfig::default()
            })
            .expect("a backend"),
        )
        .expect("the login begins");
        let url = login.authorization_url.as_str();
        let case = format!("{backend} {client_id:?}: {url}");
        assert_eq!(
            url.contains(&format!("state={}", login.state)),
            carries_state,
            "{case}"
        );
        assert!(login.state_matches(&login.state), "{case}");
        assert_eq!(
            login.state_matches("another-login-s"),
            !carries_state,
            "{case}"
        );
    }
}

/// A callback under another login's state, a stale tab or another login's browser, is
/// refused by the listener and the wait goes on, so the code this login asked for still
/// lands; the page claims no success, since the exchange comes after it.
#[tokio::test]
async fn the_loopback_listener_refuses_a_stale_state_and_keeps_listening() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    let accept = tokio::spawn(accept_codex_callback(
        listener,
        "good",
        std::time::Duration::from_secs(10),
    ));
    let answer = |query: &'static str| async move {
        let mut stream = tokio::net::TcpStream::connect(address)
            .await
            .expect("connect");
        stream
            .write_all(
                format!("GET /auth/callback?{query} HTTP/1.1\r\nHost: localhost\r\n\r\n")
                    .as_bytes(),
            )
            .await
            .expect("write");
        let mut response = String::new();
        stream.read_to_string(&mut response).await.expect("read");
        response
    };

    let refused = answer("code=c1&state=stale").await;
    assert!(refused.starts_with("HTTP/1.1 400"), "{refused}");
    assert!(refused.contains("Authorization refused"), "{refused}");
    assert!(
        !accept.is_finished(),
        "the wait goes on past a callback that is not this login's"
    );

    let accepted = answer("code=c2&state=good").await;
    assert!(accepted.starts_with("HTTP/1.1 200"), "{accepted}");
    assert!(
        !accepted.contains("successful"),
        "no claim of success ahead of the exchange: {accepted}"
    );
    let (code, state) = accept
        .await
        .expect("join")
        .expect("the login's own callback");
    assert_eq!((code.as_str(), state.as_str()), ("c2", "good"));
}

/// A connection that never sends, as a browser's speculative one, holds the listener for a
/// few seconds at most, and an error under no state is nobody's answer to this login: the
/// login's own callback still lands after both.
///
/// On the real clock: a paused one skips ahead whenever the runtime finds nothing ready, and
/// macOS delivers loopback bytes a moment after the write returns, so it would skip the wait on
/// a request still in flight and drop it unread, which the client sees as a reset.
#[tokio::test]
async fn the_loopback_listener_waits_past_an_idle_connection_and_a_stateless_error() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    let accept = tokio::spawn(accept_codex_callback(
        listener,
        "good",
        std::time::Duration::from_secs(60),
    ));
    let _idle = tokio::net::TcpStream::connect(address)
        .await
        .expect("connect");
    let answer = |query: &'static str| async move {
        let mut stream = tokio::net::TcpStream::connect(address)
            .await
            .expect("connect");
        stream
            .write_all(
                format!("GET /auth/callback?{query} HTTP/1.1\r\nHost: localhost\r\n\r\n")
                    .as_bytes(),
            )
            .await
            .expect("write");
        let mut response = String::new();
        stream.read_to_string(&mut response).await.expect("read");
        response
    };

    let refused = answer("error=access_denied").await;
    assert!(refused.starts_with("HTTP/1.1 400"), "{refused}");
    let accepted = answer("code=c2&state=good").await;
    assert!(accepted.starts_with("HTTP/1.1 200"), "{accepted}");
    let (code, _) = accept
        .await
        .expect("join")
        .expect("the login's own callback");
    assert_eq!(code, "c2");
}

/// The sign-in link is Codex 0.180.0's own, its parameters in the order the client lists them.
#[test]
fn the_codex_authorize_url_is_the_clients_own() {
    let url = build_codex_authorize_url(
        "app_test",
        "ch",
        "st",
        "http://127.0.0.1:1455/auth/callback",
    )
    .unwrap();
    assert_eq!(
        url,
        "https://auth.openai.com/oauth/authorize?response_type=code&client_id=app_test&\
         redirect_uri=http%3A%2F%2F127.0.0.1%3A1455%2Fauth%2Fcallback&code_challenge=ch&\
         code_challenge_method=S256&state=st&\
         scope=openid+profile+email+offline_access+api.connectors.read+api.connectors.invoke&\
         id_token_add_organizations=true&codex_cli_simplified_flow=true&originator=codex_cli_rs"
    );
}

/// A Codex login's code exchange is the form Codex 0.180.0 posts, as its capture shows it: the
/// members in the client's order, encoded as a form encodes them.
#[tokio::test]
async fn a_codex_code_exchange_is_worded_as_codex_words_it() {
    let (endpoint, received) = answering_token_endpoint(
        r#"{"id_token":null,"access_token":"at","refresh_token":"rt"}"#.to_string(),
    );

    exchange_codex_code(
        "the-code_1.x",
        "the_verifier-1.x",
        "app_test",
        "http://127.0.0.1:1455/auth/callback",
        &endpoint,
    )
    .await
    .expect("the exchange is granted");

    let (headers, body) = received.join().expect("the stub thread");
    assert_eq!(
        headers.first().map(String::as_str),
        Some("content-type: application/x-www-form-urlencoded")
    );
    assert_eq!(
        body,
        "grant_type=authorization_code&client_id=app_test&code=the-code_1.x&\
         redirect_uri=http%3A%2F%2F127.0.0.1%3A1455%2Fauth%2Fcallback&\
         code_verifier=the_verifier-1.x"
    );
}

#[test]
fn a_backend_name_parses_only_when_meka_has_it() {
    assert_eq!(
        validate_backend("claude-subscription").expect("a backend Meka has"),
        config::Backend::ClaudeSubscription
    );
    assert!(validate_backend("bogus").is_err());
}

#[test]
fn parse_codex_callback_query_match_and_decode() {
    let request = "GET /auth/callback?code=hello%20world&state=s%23t HTTP/1.1\r\n\r\n";
    match parse_codex_callback_query(request) {
        CodexCallback::Match { code, state } => {
            assert_eq!(code, "hello world");
            assert_eq!(state, "s#t");
        }
        _ => panic!("expected Match"),
    }
}

#[test]
fn parse_codex_callback_query_non_callback_and_error() {
    assert!(matches!(
        parse_codex_callback_query("GET /favicon.ico HTTP/1.1\r\n\r\n"),
        CodexCallback::NotCallback
    ));
    match parse_codex_callback_query("GET /auth/callback?error=access_denied HTTP/1.1\r\n\r\n") {
        CodexCallback::AuthError(message) => assert_eq!(message, "access_denied"),
        _ => panic!("expected AuthError"),
    }
}

#[test]
fn extract_codex_paste_full_url() {
    // A real redirect URL: base64url code with '.'/'-'/'_', '+' in scope, all left intact.
    let url = "http://localhost:1455/auth/callback?code=ac_K0pPCDWiHyd5jWO_FqWeDB8-52rj9Dw-YxgEnqp5HAo.zDNcq5vdPneTieVAgYERv7yr5AhoiUbMAgpMjEuGnhs&scope=openid+profile+email+offline_access+api.connectors.read+api.connectors.invoke&state=uw-OxzrtaH6ZqtaJtuN7dvDZY0eM5ka7yn_zshisEi0";
    match extract_codex_paste(url) {
        CodexCallback::Match { code, state } => {
            assert_eq!(
                code,
                "ac_K0pPCDWiHyd5jWO_FqWeDB8-52rj9Dw-YxgEnqp5HAo.zDNcq5vdPneTieVAgYERv7yr5AhoiUbMAgpMjEuGnhs"
            );
            assert_eq!(state, "uw-OxzrtaH6ZqtaJtuN7dvDZY0eM5ka7yn_zshisEi0");
        }
        _ => panic!("expected Match"),
    }
}

#[test]
fn extract_codex_paste_bare_query_and_trim_and_fragment() {
    match extract_codex_paste("  code=abc&state=xyz#frag \n") {
        CodexCallback::Match { code, state } => {
            assert_eq!(code, "abc");
            assert_eq!(state, "xyz");
        }
        _ => panic!("expected Match"),
    }
}

#[test]
fn extract_codex_paste_error_and_missing() {
    match extract_codex_paste("http://localhost:1455/auth/callback?error=access_denied") {
        CodexCallback::AuthError(message) => assert_eq!(message, "access_denied"),
        _ => panic!("expected AuthError"),
    }
    assert!(matches!(
        extract_codex_paste("http://localhost:1455/auth/callback?code=only"),
        CodexCallback::Malformed(_)
    ));
}

#[test]
fn extract_codex_account_id_and_expiration() {
    let payload = serde_json::json!({
        "exp": 1_700_000_000,
        "https://api.openai.com/auth": { "chatgpt_account_id": "ws-1" }
    });
    let body = URL_SAFE_NO_PAD.encode(payload.to_string().as_bytes());
    let jwt = format!("h.{body}.s");
    assert_eq!(extract_codex_account_id(&jwt).as_deref(), Some("ws-1"));
    assert_eq!(extract_jwt_expiration_millis(&jwt), Some(1_700_000_000_000));
}

/// An access token whose `exp` is past what milliseconds can hold reads as far future, never as a
/// past instant that would expire the credential the exchange just stored.
#[test]
fn an_expiry_past_what_milliseconds_hold_reads_as_far_future() {
    let payload = serde_json::json!({ "exp": i64::MAX / 1000 + 1 });
    let body = URL_SAFE_NO_PAD.encode(payload.to_string().as_bytes());
    let jwt = format!("h.{body}.s");
    assert_eq!(extract_jwt_expiration_millis(&jwt), Some(i64::MAX));
}

/// Each subscription backend gets its *own* vendor's login, not merely "an OAuth flow": the
/// client ids, scopes and callbacks differ and are not interchangeable.
///
/// That every backend *has* a flow is the compiler's to check: `credential_kind` matches
/// [`config::Backend`] exhaustively, so no arm can end in `unreachable!()`.
#[test]
fn each_subscription_backend_gets_its_own_vendors_login() {
    assert_eq!(
        credential_kind(config::Backend::ClaudeSubscription),
        CredentialKind::ClaudeLogin
    );
    assert_eq!(
        credential_kind(config::Backend::ChatGptSubscription),
        CredentialKind::ChatGptLogin
    );
    assert_eq!(
        credential_kind(config::Backend::GoogleAiSubscription),
        CredentialKind::GoogleAiLogin
    );
    assert_eq!(
        credential_kind(config::Backend::OpenAiResponses),
        CredentialKind::ApiKey
    );
    assert_eq!(
        credential_kind(config::Backend::GeminiInteractions),
        CredentialKind::ApiKey
    );
}

/// The same as the Claude test below, for the other subscription backend.
///
/// A sibling rather than a duplicate: the Codex login reaches a *different* exchange helper
/// with a different body encoding and its own hardcoded constant, so the Claude test says
/// nothing about it. Threading the endpoint into one of two mints and not the other is
/// exactly the one-door-of-two shape the rest of the suite closes.
#[tokio::test]
async fn the_codex_exchange_posts_to_the_profiles_token_endpoint() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let received = std::thread::spawn(move || {
        use std::io::Read;
        let (mut stream, _) = listener.accept().expect("accept");
        let mut buffer = [0_u8; 1024];
        let read = stream.read(&mut buffer).unwrap_or(0);
        String::from_utf8_lossy(&buffer[..read]).to_string()
    });

    let endpoint = format!("http://127.0.0.1:{port}/codex/own/token");
    let _ = exchange_codex_code(
        "code",
        "verifier",
        "a-client",
        "http://localhost:1455/auth/callback",
        &endpoint,
    )
    .await;

    let request = received.join().expect("the stub thread");
    assert!(
        request.starts_with("POST /codex/own/token "),
        "the exchange must post to the account's endpoint, got: {}",
        request.lines().next().unwrap_or_default()
    );
}

/// A token endpoint that answers one request with `answer` and hands back what it was sent: the
/// header lines but `host` and `content-length`, and the body.
fn answering_token_endpoint(
    answer: String,
) -> (String, std::thread::JoinHandle<(Vec<String>, String)>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let received = std::thread::spawn(move || {
        use std::io::{Read, Write};
        let (mut stream, _) = listener.accept().expect("accept");
        let mut request = Vec::new();
        let mut chunk = [0_u8; 1024];
        // The whole request, so the answer is not written over a body still arriving.
        let (head, body) = loop {
            let read = stream.read(&mut chunk).expect("the request");
            request.extend_from_slice(&chunk[..read]);
            let text = String::from_utf8_lossy(&request).to_string();
            let Some((head, body)) = text.split_once("\r\n\r\n") else {
                continue;
            };
            let length = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length: "))
                .and_then(|length| length.parse::<usize>().ok())
                .unwrap_or(0);
            if body.len() >= length {
                break (head.to_string(), body.to_string());
            }
        };
        write!(
            stream,
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: \
             {}\r\nconnection: close\r\n\r\n{answer}",
            answer.len()
        )
        .expect("answer the exchange");
        let headers = head
            .lines()
            .skip(1)
            .filter(|line| !line.starts_with("host: ") && !line.starts_with("content-length: "))
            .map(str::to_string)
            .collect();
        (headers, body)
    });
    (format!("http://127.0.0.1:{port}/token"), received)
}

/// A Claude login records the scopes the issuer says it granted, which a refresh of the token
/// builds its own `scope` from, and one whose answer states none, or states its `scope` as
/// something other than a string, records none.
#[tokio::test]
async fn a_claude_login_records_the_scopes_it_was_granted() {
    for (scope_member, recorded) in [
        (
            r#","scope":"user:profile user:inference""#,
            Some(vec![
                "user:profile".to_string(),
                "user:inference".to_string(),
            ]),
        ),
        ("", None),
        (r#","scope":["user:profile","user:inference"]"#, None),
    ] {
        let (endpoint, received) = answering_token_endpoint(format!(
            r#"{{"access_token":"at","refresh_token":"rt","expires_in":3600{scope_member}}}"#
        ));

        let credential = exchange_claude_code("code", "verifier", "a-client", "state", &endpoint)
            .await
            .expect("the exchange is granted");
        received.join().expect("the stub thread");

        let AuthCredential::OAuthToken { scopes, .. } = credential else {
            panic!("a login mints an OAuth credential");
        };
        assert_eq!(scopes, recorded, "answered with `{scope_member}`");
    }
}

/// A login's code exchange is the request Claude Code 2.1.357 sends its token endpoint, as its
/// capture shows it: the body's members in the client's order, under the headers of the HTTP
/// library the client reaches that endpoint with, its encodings less the `compress` Meka does not
/// decode.
#[tokio::test]
async fn a_claude_code_exchange_is_worded_as_claude_code_words_it() {
    let (endpoint, received) = answering_token_endpoint(
        r#"{"access_token":"at","refresh_token":"rt","expires_in":3600}"#.to_string(),
    );

    exchange_claude_code(
        "the-code",
        "the-verifier",
        "a-client",
        "the-state",
        &endpoint,
    )
    .await
    .expect("the exchange is granted");

    let (headers, body) = received.join().expect("the stub thread");
    assert_eq!(headers, [
        "accept: application/json, text/plain, */*",
        "content-type: application/json",
        "user-agent: axios/1.15.2",
        "accept-encoding: gzip, deflate, br",
    ]);
    assert_eq!(
        body,
        r#"{"grant_type":"authorization_code","code":"the-code","redirect_uri":"https://platform.claude.com/oauth/code/callback","client_id":"a-client","code_verifier":"the-verifier","state":"the-state"}"#
    );
}

/// The code exchange goes to the account's endpoint, not the built-in one.
///
/// The account's `client_id` reaches the mint because a grant issued to the default client and
/// then claimed by a custom one dies at its first refresh. The endpoint is the same rule one
/// field over: if refresh read `oauth_token_url` while the mint posted to a constant, the
/// documented pair (`--client-id` with `--oauth-token-url`) could not complete a login at all.
///
/// A real socket rather than a URL assertion, because a helper that took the endpoint and
/// posted somewhere else would satisfy any signature check. The stub answers nothing useful and
/// the exchange fails afterwards; that the request *arrived* there is the whole claim.
///
/// The browser leg means no test can drive the Claude login end to end, so the link between the
/// account's field and this argument is held by the compiler instead: dropping it makes
/// `oauth_token_url` an unused parameter, which CI's `-D warnings` turns into a build failure.
#[tokio::test]
async fn the_code_exchange_posts_to_the_profiles_token_endpoint() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let received = std::thread::spawn(move || {
        use std::io::Read;
        let (mut stream, _) = listener.accept().expect("accept");
        let mut buffer = [0_u8; 1024];
        let read = stream.read(&mut buffer).unwrap_or(0);
        String::from_utf8_lossy(&buffer[..read]).to_string()
    });

    let endpoint = format!("http://127.0.0.1:{port}/its/own/token");
    // Fails once the stub hangs up; the assertion is about where it went.
    let _ = exchange_claude_code("code", "verifier", "a-client", "state", &endpoint).await;

    let request = received.join().expect("the stub thread");
    assert!(
        request.starts_with("POST /its/own/token "),
        "the exchange must post to the account's endpoint, got: {}",
        request.lines().next().unwrap_or_default()
    );
}

/// The sign-in link is the Antigravity CLI 1.6.1's own, its parameters in the order the client
/// lists them.
#[test]
fn the_google_ai_subscription_authorize_url_is_the_clients_own() {
    let url =
        build_google_ai_subscription_authorize_url("cid.apps.googleusercontent.com", "ch", "st")
            .expect("the URL builds");
    assert_eq!(
        url,
        "https://accounts.google.com/o/oauth2/auth?access_type=offline&\
         client_id=cid.apps.googleusercontent.com&code_challenge=ch&code_challenge_method=S256&\
         prompt=consent&redirect_uri=https%3A%2F%2Fantigravity.google%2Foauth-callback&\
         response_type=code&scope=https%3A%2F%2Fwww.googleapis.com%2Fauth%2Fflexible-api&state=st"
    );
}

/// The terms of an account on `backend` that states nothing else.
fn terms_of(backend: config::Backend) -> LoginTerms {
    LoginTerms::of(&config::AccountConfig {
        backend: backend.name().to_string(),
        ..config::AccountConfig::default()
    })
    .expect("a backend")
}

/// A `google-ai-subscription` login is minted under the account's client and against its token
/// endpoint and its `base_url` where it states them, and the client's own otherwise. Its page shows
/// a code, so nothing listens for the browser.
#[test]
fn a_google_ai_subscription_login_is_begun_on_what_the_account_states() {
    let backend = config::Backend::GoogleAiSubscription;
    let stated = BrowserLogin::begin(
        &LoginTerms::of(&config::AccountConfig {
            backend: backend.name().to_string(),
            client_id: Some("cid.apps.googleusercontent.com".to_string()),
            oauth_token_url: Some("http://127.0.0.1:1/token".to_string()),
            base_url: Some("http://127.0.0.1:1".to_string()),
            ..config::AccountConfig::default()
        })
        .expect("a backend"),
    )
    .expect("the login begins");
    assert_eq!(stated.kind, CredentialKind::GoogleAiLogin);
    assert_eq!(stated.client_id, "cid.apps.googleusercontent.com");
    assert_eq!(stated.token_url, "http://127.0.0.1:1/token");
    assert_eq!(stated.base_url.as_deref(), Some("http://127.0.0.1:1"));
    assert_eq!(stated.redirect_uri, GOOGLE_AI_SUBSCRIPTION_REDIRECT_URI);
    assert!(
        stated
            .authorization_url
            .contains("client_id=cid.apps.googleusercontent.com&")
            && stated
                .authorization_url
                .ends_with(&format!("&state={}", stated.state)),
        "{}",
        stated.authorization_url
    );
    assert!(!stated.listens_on_loopback());
    assert_eq!(stated.paste(), Paste::AuthorizationCode);

    let unstated = BrowserLogin::begin(&terms_of(backend)).expect("the login begins");
    assert_eq!(unstated.client_id, DEFAULT_GOOGLE_AI_SUBSCRIPTION_CLIENT_ID);
    assert_eq!(unstated.token_url, DEFAULT_GOOGLE_AI_SUBSCRIPTION_TOKEN_URL);
    assert_eq!(unstated.base_url, None);
}

/// What the person pastes into a `google-ai-subscription` login is the code Google's page shows, or
/// the URL the browser was sent to, whose query carries the code beside the login's state. A URL
/// that states an error, or no code, is refused.
#[test]
fn a_google_ai_subscription_paste_is_the_code_or_the_callback_url() {
    let login = BrowserLogin::begin(&terms_of(config::Backend::GoogleAiSubscription))
        .expect("the login begins");
    assert_eq!(
        login.parse_pasted("  4/0AbC-dEf_g \n").expect("a code"),
        ("4/0AbC-dEf_g".to_string(), None)
    );
    assert_eq!(
        login
            .parse_pasted(
                "https://antigravity.google/oauth-callback?state=st&code=4%2F0AbC-dEf_g&\
                 scope=https%3A%2F%2Fwww.googleapis.com%2Fauth%2Fflexible-api#"
            )
            .expect("a callback URL"),
        ("4/0AbC-dEf_g".to_string(), Some("st".to_string()))
    );
    let denied = login
        .parse_pasted("https://antigravity.google/oauth-callback?error=access_denied&state=st")
        .expect_err("a denial is refused");
    assert_eq!(
        denied.to_string(),
        "the authorization server rejected the login: access_denied"
    );
    let codeless = login
        .parse_pasted("https://antigravity.google/oauth-callback?state=st")
        .expect_err("a URL with no code is refused");
    assert!(codeless.to_string().starts_with("no 'code' in that URL"));
    assert!(login.parse_pasted("   ").is_err());
}

/// One request an [`answering_endpoint`] was sent: its request line, its header lines but `Host`
/// and `Content-Length`, and its body.
struct ReceivedRequest {
    line: String,
    headers: Vec<String>,
    body: String,
}

/// An endpoint that answers one request with each of `answers`, a status line and a JSON body, in
/// the order the requests arrive, and hands back what it was sent, beside its origin.
fn answering_endpoint(
    answers: Vec<(&'static str, &'static str)>,
) -> (String, std::thread::JoinHandle<Vec<ReceivedRequest>>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let received = std::thread::spawn(move || {
        use std::io::{Read, Write};
        let mut requests = Vec::new();
        for (status_line, answer) in answers {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut request = Vec::new();
            let mut chunk = [0_u8; 1024];
            // The whole request, so the answer is not written over a body still arriving.
            let (head, body) = loop {
                let read = stream.read(&mut chunk).expect("the request");
                request.extend_from_slice(&chunk[..read]);
                let text = String::from_utf8_lossy(&request).to_string();
                let Some((head, body)) = text.split_once("\r\n\r\n") else {
                    continue;
                };
                let length = head
                    .lines()
                    .find_map(|line| line.strip_prefix("Content-Length: "))
                    .and_then(|length| length.parse::<usize>().ok())
                    .unwrap_or(0);
                if body.len() >= length {
                    break (head.to_string(), body.to_string());
                }
            };
            write!(
                stream,
                "HTTP/1.1 {status_line}\r\ncontent-type: application/json\r\ncontent-length: \
                 {}\r\nconnection: close\r\n\r\n{answer}",
                answer.len()
            )
            .expect("answer the request");
            let mut lines = head.lines().map(str::to_string);
            requests.push(ReceivedRequest {
                line: lines.next().expect("a request line"),
                headers: lines
                    .filter(|line| {
                        !line.starts_with("Host: ") && !line.starts_with("Content-Length: ")
                    })
                    .collect(),
                body,
            });
        }
        requests
    });
    (format!("http://127.0.0.1:{port}"), received)
}

/// What Google's token endpoint answered the Antigravity CLI's code exchange with, its masked
/// members named.
const GOOGLE_AI_SUBSCRIPTION_EXCHANGE_ANSWER: &str = r#"{"access_token":"exchanged","expires_in":3599,"refresh_token":"1//rt","scope":"openid https://www.googleapis.com/auth/userinfo.email","token_type":"Bearer","id_token":"masked"}"#;

/// What it answered the refresh that follows with: the six scopes, and no refresh token.
const GOOGLE_AI_SUBSCRIPTION_REFRESH_ANSWER: &str = r#"{"access_token":"refreshed","expires_in":3599,"scope":"https://www.googleapis.com/auth/aicode https://www.googleapis.com/auth/cclog https://www.googleapis.com/auth/cloud-platform https://www.googleapis.com/auth/experimentsandconfigs https://www.googleapis.com/auth/userinfo.email https://www.googleapis.com/auth/userinfo.profile","token_type":"Bearer","id_token":"masked"}"#;

/// What Cloud Code answers `loadCodeAssist` with for an account that has a project.
const GOOGLE_AI_SUBSCRIPTION_PROJECT_ANSWER: &str =
    r#"{"cloudaicompanionProject":"test-project","paidTier":{"id":"g1-pro-tier"}}"#;

/// The header lines Go's HTTP client writes on a token call, beside the host and the length, and
/// the one reqwest adds that the client does not send.
const GO_TOKEN_CALL_HEADERS: [&str; 4] = [
    "User-Agent: Go-http-client/1.1",
    "Content-Type: application/x-www-form-urlencoded",
    "Accept-Encoding: gzip",
    "Accept: */*",
];

/// A form body read back as its pairs in order, so a test holds whatever the secret's value is.
fn form_pairs(body: &str) -> Vec<(String, String)> {
    url::form_urlencoded::parse(body.as_bytes())
        .into_owned()
        .collect()
}

/// A `google-ai-subscription` login is the three requests the Antigravity CLI 1.6.1 signs in with,
/// in its order: the code exchange, at once a refresh naming the six scopes, and the read of the
/// account's project under the token the refresh returned. Each token call is the client's form,
/// its members in its order under the headers Go's HTTP client writes. The credential is the
/// refreshed access token with its scopes, beside the exchange's refresh token.
#[tokio::test]
async fn a_google_ai_subscription_login_is_the_client_s_three_requests_in_order() {
    let (origin, received) = answering_endpoint(vec![
        ("200 OK", GOOGLE_AI_SUBSCRIPTION_EXCHANGE_ANSWER),
        ("200 OK", GOOGLE_AI_SUBSCRIPTION_REFRESH_ANSWER),
        ("200 OK", GOOGLE_AI_SUBSCRIPTION_PROJECT_ANSWER),
    ]);

    let credential = exchange_google_ai_subscription_code(
        "4/0AbC-dEf_g",
        "the_verifier-1.x",
        "cid.apps.googleusercontent.com",
        &format!("{origin}/token"),
        Some(&origin),
    )
    .await
    .expect("the login is granted");

    let AuthCredential::OAuthToken {
        access_token,
        refresh_token,
        expires_at,
        account_id,
        scopes,
    } = credential
    else {
        panic!("a login mints an OAuth credential");
    };
    assert_eq!(access_token, "refreshed");
    assert_eq!(refresh_token.as_deref(), Some("1//rt"));
    assert!(expires_at.is_some());
    assert_eq!(account_id, None);
    assert_eq!(scopes.map(|scopes| scopes.len()), Some(6));

    let requests = received.join().expect("the stub thread");
    let [exchange, refresh, project] = requests.as_slice() else {
        panic!("three requests");
    };
    let pair = |name: &str, value: &str| (name.to_string(), value.to_string());

    assert_eq!(exchange.line, "POST /token HTTP/1.1");
    assert_eq!(exchange.headers, GO_TOKEN_CALL_HEADERS);
    assert_eq!(form_pairs(&exchange.body), [
        pair("client_id", "cid.apps.googleusercontent.com"),
        pair("client_secret", GOOGLE_AI_SUBSCRIPTION_CLIENT_SECRET),
        pair("code", "4/0AbC-dEf_g"),
        pair("code_verifier", "the_verifier-1.x"),
        pair("grant_type", "authorization_code"),
        pair("redirect_uri", "https://antigravity.google/oauth-callback"),
        pair(
            "scope",
            "openid https://www.googleapis.com/auth/userinfo.email"
        ),
    ]);
    assert!(
        exchange.body.ends_with(
            "&code=4%2F0AbC-dEf_g&code_verifier=the_verifier-1.x&grant_type=authorization_code&\
             redirect_uri=https%3A%2F%2Fantigravity.google%2Foauth-callback&\
             scope=openid+https%3A%2F%2Fwww.googleapis.com%2Fauth%2Fuserinfo.email"
        ),
        "{}",
        exchange.body
    );

    assert_eq!(refresh.line, "POST /token HTTP/1.1");
    assert_eq!(refresh.headers, GO_TOKEN_CALL_HEADERS);
    assert_eq!(form_pairs(&refresh.body), [
        pair("client_id", "cid.apps.googleusercontent.com"),
        pair("client_secret", GOOGLE_AI_SUBSCRIPTION_CLIENT_SECRET),
        pair("grant_type", "refresh_token"),
        pair("refresh_token", "1//rt"),
        pair(
            "scope",
            "https://www.googleapis.com/auth/cloud-platform \
             https://www.googleapis.com/auth/userinfo.email \
             https://www.googleapis.com/auth/userinfo.profile \
             https://www.googleapis.com/auth/cclog \
             https://www.googleapis.com/auth/experimentsandconfigs \
             https://www.googleapis.com/auth/aicode",
        ),
    ]);

    assert_eq!(project.line, "POST /v1internal:loadCodeAssist HTTP/1.1");
    assert_eq!(project.body, r#"{"metadata":{"ideType":"ANTIGRAVITY"}}"#);
    assert!(
        project
            .headers
            .contains(&"Authorization: Bearer refreshed".to_string()),
        "{:?}",
        project.headers
    );
}

/// A login's credential expires the lifetime its token states after the login is granted: the
/// refresh's here, which is the token kept, and not the exchange's.
#[tokio::test]
async fn a_google_ai_subscription_login_s_credential_expires_its_stated_lifetime_from_now() {
    let now = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_millis() as i64)
    };
    let (origin, received) = answering_endpoint(vec![
        ("200 OK", GOOGLE_AI_SUBSCRIPTION_EXCHANGE_ANSWER),
        (
            "200 OK",
            r#"{"access_token":"refreshed","expires_in":1234,"token_type":"Bearer"}"#,
        ),
        ("200 OK", GOOGLE_AI_SUBSCRIPTION_PROJECT_ANSWER),
    ]);

    let before = now();
    let credential = exchange_google_ai_subscription_code(
        "4/0AbC-dEf_g",
        "the_verifier-1.x",
        "cid.apps.googleusercontent.com",
        &format!("{origin}/token"),
        Some(&origin),
    )
    .await
    .expect("the login is granted");
    let after = now();

    let AuthCredential::OAuthToken { expires_at, .. } = credential else {
        panic!("a login mints an OAuth credential");
    };
    let expires_at = expires_at.expect("an expiry");
    assert!(
        (before + 1_234_000..=after + 1_234_000).contains(&expires_at),
        "{expires_at} from {before} to {after}"
    );
    received.join().expect("the stub thread");
}

/// A refresh answer that states no lifetime makes the credential the backend's own refresh would
/// make of it, with an expiry: the login and the backend read a refresh by one rule, and a
/// credential left without an expiry reads as due on every request.
#[tokio::test]
async fn a_google_ai_subscription_login_reads_its_refresh_as_the_backend_does() {
    let (origin, received) = answering_endpoint(vec![
        ("200 OK", GOOGLE_AI_SUBSCRIPTION_EXCHANGE_ANSWER),
        (
            "200 OK",
            r#"{"access_token":"refreshed","token_type":"Bearer"}"#,
        ),
        ("200 OK", GOOGLE_AI_SUBSCRIPTION_PROJECT_ANSWER),
    ]);

    let credential = exchange_google_ai_subscription_code(
        "4/0AbC-dEf_g",
        "the_verifier-1.x",
        "cid.apps.googleusercontent.com",
        &format!("{origin}/token"),
        Some(&origin),
    )
    .await
    .expect("the login is granted");

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as i64);
    let AuthCredential::OAuthToken {
        expires_at,
        refresh_token,
        ..
    } = credential
    else {
        panic!("a login mints an OAuth credential");
    };
    assert!(
        expires_at.is_some_and(|expires_at| expires_at > now),
        "{expires_at:?} against {now}"
    );
    assert_eq!(refresh_token.as_deref(), Some("1//rt"));
    received.join().expect("the stub thread");
}

/// An account the Antigravity CLI never set up has no Cloud Code project, and Meka does not onboard
/// one: the login is refused in Meka's own words, naming the remedy, and keeps no credential.
#[tokio::test]
async fn a_google_ai_subscription_login_refuses_an_account_with_no_project() {
    let (origin, received) = answering_endpoint(vec![
        ("200 OK", GOOGLE_AI_SUBSCRIPTION_EXCHANGE_ANSWER),
        ("200 OK", GOOGLE_AI_SUBSCRIPTION_REFRESH_ANSWER),
        ("200 OK", r#"{"currentTier":{"id":"free-tier"}}"#),
    ]);

    let error = exchange_google_ai_subscription_code(
        "code",
        "verifier",
        "a-client",
        &format!("{origin}/token"),
        Some(&origin),
    )
    .await
    .expect_err("an account with no project is refused");
    received.join().expect("the stub thread");

    assert_eq!(
        error.to_string(),
        "the account has no Cloud Code project; sign in with the Antigravity CLI once to set it \
         up, then log in again"
    );
    assert!(error.downcast_ref::<LoginRejected>().is_none());
    assert!(error.downcast_ref::<LoginUnanswered>().is_none());
}

/// A call of the login that a status rejects is the server's rejection, in its words behind the
/// call's name: the code, the refresh, and the project read, whose body a suspended account answers
/// with the reason and where to appeal, shown whole. A call with no answer Meka can read is the
/// endpoint's failure: an exchange answered with no refresh token, and a project read nothing
/// answers. Each ends the login as its kind, with nothing sent after it.
#[tokio::test]
async fn a_google_ai_subscription_login_tells_a_rejection_from_an_unanswered_call() {
    const SUSPENDED: &str = r#"{"error":{"code":403,"message":"This account has been suspended.","status":"PERMISSION_DENIED","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"TOS_VIOLATION","metadata":{"appeal_url":"https://antigravity.google/appeal"}}]}}"#;
    let ended = |answers: Vec<(&'static str, &'static str)>| async move {
        let (origin, received) = answering_endpoint(answers);
        let error = exchange_google_ai_subscription_code(
            "code",
            "verifier",
            "a-client",
            &format!("{origin}/token"),
            Some(&origin),
        )
        .await
        .expect_err("the login ends");
        // Every scripted answer was asked for.
        received.join().expect("the stub thread");
        error
    };
    let rejected_with = |error: &anyhow::Error, opening: &str, holding: &str| {
        error.downcast_ref::<LoginRejected>().is_some()
            && error.to_string().starts_with(opening)
            && error.to_string().contains(holding)
    };

    let rejected = ended(vec![(
        "400 Bad Request",
        r#"{"error":"invalid_grant","error_description":"Malformed auth code."}"#,
    )])
    .await;
    assert!(
        rejected_with(
            &rejected,
            "Google AI subscription token exchange failed (400 Bad Request): ",
            "invalid_grant"
        ),
        "{rejected}"
    );

    let rejected = ended(vec![
        ("200 OK", GOOGLE_AI_SUBSCRIPTION_EXCHANGE_ANSWER),
        ("400 Bad Request", r#"{"error":"invalid_scope"}"#),
    ])
    .await;
    assert!(
        rejected_with(
            &rejected,
            "Google AI subscription token refresh failed (400 Bad Request): ",
            "invalid_scope"
        ),
        "{rejected}"
    );

    let rejected = ended(vec![
        ("200 OK", GOOGLE_AI_SUBSCRIPTION_EXCHANGE_ANSWER),
        ("200 OK", GOOGLE_AI_SUBSCRIPTION_REFRESH_ANSWER),
        ("403 Forbidden", SUSPENDED),
    ])
    .await;
    assert!(
        rejected_with(
            &rejected,
            "Google AI subscription project read failed (403 Forbidden): ",
            SUSPENDED
        ),
        "{rejected}"
    );

    let unanswered = ended(vec![(
        "200 OK",
        r#"{"access_token":"exchanged","expires_in":3599}"#,
    )])
    .await;
    assert!(
        unanswered.downcast_ref::<LoginUnanswered>().is_some()
            && unanswered.to_string() == "the token exchange answered with no refresh token",
        "{unanswered}"
    );

    // The token endpoint answers; nothing listens where the project is asked.
    let (origin, received) = answering_endpoint(vec![
        ("200 OK", GOOGLE_AI_SUBSCRIPTION_EXCHANGE_ANSWER),
        ("200 OK", GOOGLE_AI_SUBSCRIPTION_REFRESH_ANSWER),
    ]);
    let refused = meka_base::error::RefusedPort::for_test();
    let unanswered = exchange_google_ai_subscription_code(
        "code",
        "verifier",
        "a-client",
        &format!("{origin}/token"),
        Some(&format!("http://127.0.0.1:{}", refused.port())),
    )
    .await
    .expect_err("an unreachable endpoint ends the login");
    received.join().expect("the stub thread");
    assert!(
        unanswered.downcast_ref::<LoginUnanswered>().is_some(),
        "{unanswered}"
    );
    // The sentence carries the cause as the system says it, which the transport's own outer
    // sentence leaves out.
    let cause = std::net::TcpStream::connect(("127.0.0.1", refused.port()))
        .expect_err("nothing listens there")
        .to_string();
    assert!(
        unanswered
            .to_string()
            .starts_with("Google AI subscription project read was not answered: ")
            && unanswered.to_string().contains(&cause),
        "{unanswered} against {cause}"
    );
}

/// A call of the login answered with a redirect is rejected naming where it pointed, which is the
/// fact that corrects the account's URL: the client follows none, so the grant and the token go
/// nowhere the account did not name. What the location carries in its query is not relayed.
#[tokio::test]
async fn a_google_ai_subscription_login_names_where_a_redirect_pointed() {
    // The stub writes its status line as given, which here carries the header a redirect has.
    let (origin, received) = answering_endpoint(vec![(
        "302 Found\r\nLocation: https://elsewhere.example/token?key=secret",
        "",
    )]);
    let error = exchange_google_ai_subscription_code(
        "code",
        "verifier",
        "a-client",
        &format!("{origin}/token"),
        Some(&origin),
    )
    .await
    .expect_err("a redirect ends the login");
    received.join().expect("the stub thread");
    assert!(error.downcast_ref::<LoginRejected>().is_some(), "{error}");
    assert_eq!(
        error.to_string(),
        "Google AI subscription token exchange failed (302 Found): the endpoint redirected to \
         'https://elsewhere.example/token'"
    );
}

/// A call of the login that got no answer Meka can use says which call it was: a token call
/// answered with something that is no token, the project read answered with something that is no
/// JSON, and the project read nothing answers.
#[tokio::test]
async fn a_google_ai_subscription_login_names_the_call_that_got_no_answer() {
    let ended = |answers: Vec<(&'static str, &'static str)>| async move {
        let (origin, received) = answering_endpoint(answers);
        let error = exchange_google_ai_subscription_code(
            "code",
            "verifier",
            "a-client",
            &format!("{origin}/token"),
            Some(&origin),
        )
        .await
        .expect_err("the login ends");
        received.join().expect("the stub thread");
        error
    };
    let named = |error: &anyhow::Error, opening: &str| {
        error.downcast_ref::<LoginUnanswered>().is_some() && error.to_string().starts_with(opening)
    };

    let unanswered = ended(vec![("200 OK", "<html>no token</html>")]).await;
    assert!(
        named(
            &unanswered,
            "Google AI subscription token exchange answered with no token Meka can read: "
        ),
        "{unanswered}"
    );

    let unanswered = ended(vec![
        ("200 OK", GOOGLE_AI_SUBSCRIPTION_EXCHANGE_ANSWER),
        ("200 OK", r#"{"token_type":"Bearer"}"#),
    ])
    .await;
    assert!(
        named(
            &unanswered,
            "Google AI subscription token refresh answered with no token Meka can read: "
        ),
        "{unanswered}"
    );

    let unanswered = ended(vec![
        ("200 OK", GOOGLE_AI_SUBSCRIPTION_EXCHANGE_ANSWER),
        ("200 OK", GOOGLE_AI_SUBSCRIPTION_REFRESH_ANSWER),
        ("200 OK", "<html>no project</html>"),
    ])
    .await;
    assert!(
        named(
            &unanswered,
            "provider error: invalid Google AI subscription loadCodeAssist JSON: "
        ),
        "{unanswered}"
    );

    // The token endpoint answers; nothing listens where the project is asked.
    let (origin, received) = answering_endpoint(vec![
        ("200 OK", GOOGLE_AI_SUBSCRIPTION_EXCHANGE_ANSWER),
        ("200 OK", GOOGLE_AI_SUBSCRIPTION_REFRESH_ANSWER),
    ]);
    let refused = meka_base::error::RefusedPort::for_test();
    let unanswered = exchange_google_ai_subscription_code(
        "code",
        "verifier",
        "a-client",
        &format!("{origin}/token"),
        Some(&format!("http://127.0.0.1:{}", refused.port())),
    )
    .await
    .expect_err("an unreachable endpoint ends the login");
    received.join().expect("the stub thread");
    assert!(
        named(
            &unanswered,
            "Google AI subscription project read was not answered: "
        ),
        "{unanswered}"
    );
}
