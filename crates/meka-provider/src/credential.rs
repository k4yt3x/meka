//! What every OAuth-backed provider credential shares: expiry arithmetic, the refresh exchange,
//! and the rejection-and-retry policy.

use std::{sync::Arc, time::Duration};

use meka_base::error::{MekaError, ProviderRequest, Result};
use meka_store::{AuthCredential, TokenStore};

/// How long before an access token's stated expiry to refresh it, so a token cannot expire between
/// the header being built and the request arriving.
const OAUTH_REFRESH_SKEW: Duration = Duration::from_secs(5 * 60);
/// How long a refreshed access token is assumed to last when its issuer states no expiry.
///
/// An *unlabeled stored* credential being due is right: refreshing it is how it becomes labeled.
/// An unlabeled credential coming back *from that refresh* is a different thing (the issuer
/// answered and still said nothing), and treating it the same way puts every subsequent request
/// on the slow path: the credential write lock, a database re-read, and a full OAuth round trip
/// that rotates the refresh token, all serialized behind one another. Assuming a short life bounds
/// the staleness without the storm, and a token that dies sooner is corrected by its 401.
const OAUTH_ASSUMED_LIFETIME: Duration = Duration::from_secs(60 * 60);
/// `duration` after an epoch-milliseconds instant, saturating. The credential rows store expiry as
/// epoch milliseconds, which is the one place a `Duration` here meets an integer.
fn epoch_millis_after(now_millis: i64, duration: Duration) -> i64 {
    now_millis.saturating_add(i64::try_from(duration.as_millis()).unwrap_or(i64::MAX))
}
/// Expiry to record for a refreshed token whose issuer named none.
pub(crate) fn oauth_assumed_expiry(now_millis: i64) -> i64 {
    epoch_millis_after(now_millis, OAUTH_ASSUMED_LIFETIME)
}
/// Expiry to record for a refreshed token whose issuer stated `expires_in`, in seconds, or none.
///
/// An absent or nonsensical `expires_in` gets the assumed lifetime rather than `None` or "never".
/// `None` reads as due, so a token whose issuer never states an expiry would send every later
/// request back through the whole refresh path, rotating the refresh token each time. And a
/// far-future stamp pins whatever the issuer actually minted for the rest of the process: the 401
/// that would correct it forces one refresh, but a bounded guess is what makes that the exception
/// rather than the only path off a dead token.
pub(crate) fn refreshed_expiry(now_millis: i64, expires_in: Option<u64>) -> i64 {
    // `try_from` rather than `as`: the cast wraps, and it happens before the `checked_mul` that
    // makes this saturating, so an `expires_in` past `i64::MAX` would produce a negative and land
    // the expiry in the past, the refresh-every-request loop the assumed lifetime avoids.
    expires_in
        .and_then(|seconds| i64::try_from(seconds).ok())
        .and_then(|seconds| seconds.checked_mul(1000))
        .map_or_else(
            || oauth_assumed_expiry(now_millis),
            |millis| now_millis.saturating_add(millis),
        )
}
/// Whether an OAuth access token should be refreshed before the next request.
///
/// `expires_at: None` means the issuer did not say when the token expires, which is not a promise
/// that it never will. Read that way, an unlabeled token is a 401 on every request with no refresh
/// ever attempted. It is treated as due, but only when there is a refresh token to act on: without
/// one, the only thing left is to send it and let the 401 speak.
///
/// The refresh paths stamp [`oauth_assumed_expiry`] rather than handing `None` straight back, so
/// "due" here stays a one-shot rather than a per-request loop.
pub(crate) fn oauth_needs_refresh(
    expires_at: Option<i64>,
    has_refresh_token: bool,
    now_millis: i64,
) -> bool {
    match expires_at {
        Some(expiry) => epoch_millis_after(now_millis, OAUTH_REFRESH_SKEW) >= expiry,
        None => has_refresh_token,
    }
}
/// Whether a response is the backend rejecting the credential it was sent.
///
/// One predicate for every request site on the subscription backends, so a 401 means the same thing
/// on a completion, a usage probe and a profile read: refresh once and send again. A 403 is not
/// this; it is an account that lacks the permission, and no refresh changes that.
pub(crate) fn credential_was_rejected(status: reqwest::StatusCode) -> bool {
    status == reqwest::StatusCode::UNAUTHORIZED
}
/// A request site's answer to a rejected credential.
///
/// An API-key backend states no credential that refreshes: nothing to replace, nothing to add to
/// the rejection. A subscription backend names its [`SubscriptionCredential`], and the policy is
/// written here once for all of them: the token is replaced once, and a second rejection names
/// the login.
#[async_trait::async_trait]
pub(crate) trait RefreshesCredential: Sync {
    /// The credential a subscription backend's requests are made under; `None` on a backend
    /// whose credential is a key.
    fn subscription_credential(&self) -> Option<&SubscriptionCredential> {
        None
    }

    /// Whether a rejected credential has been replaced for one more attempt. `sent_authorization`
    /// is the `Authorization` header the rejected request carried, so the backend records the
    /// token that was rejected rather than whatever is current when the rejection lands, and
    /// `rejection` is what the backend answered it with.
    async fn refresh_after_rejection(
        &self,
        sent_authorization: Option<&str>,
        rejection: &MekaError,
    ) -> bool {
        match self.subscription_credential() {
            Some(credential) => {
                credential
                    .note_rejected(sent_authorization, rejection)
                    .await;
                true
            }
            None => false,
        }
    }

    /// The error to return when the credential is rejected again.
    fn with_login_remedy(&self, error: MekaError) -> MekaError {
        match self.subscription_credential() {
            Some(credential) => with_login_remedy(error, credential.account()),
            None => error,
        }
    }
}

/// Send a request, and once more on a credential the backend rejected if `refresher` can replace
/// it.
///
/// One rule for every request to a subscription backend, so a 401 means the same thing on a
/// completion, a usage probe and a profile read: refresh once and send again, and on the second
/// rejection return the error with the login remedy. `build` produces each attempt's request, so a
/// backend that refreshes does it there. `transport_error` names a send that never got an answer;
/// any status other than a rejection is the caller's to read.
///
/// `cancellation` ends the wait for the response headers, and the read of a reply that rejected the
/// credential; `meka_base::error::read_whole_reply` is the other half for every other body.
/// Dropping the send is what aborts a request on the wire, so a stop reaches a whole reply the
/// provider is still generating as fast as it reaches a stream, and this is the one place every
/// request a turn makes goes out. `build` is deliberately outside the race: a backend may be
/// refreshing its credential there, an exchange followed by a store write that must not be torn, so
/// a stop that arrives during it lands once the refreshed credential is on disk.
pub(crate) async fn send_with_one_refresh<R, B, F>(
    refresher: &R,
    request: ProviderRequest,
    transport_error: impl Fn(&reqwest::Error) -> MekaError,
    mut build: B,
    cancellation: &tokio_util::sync::CancellationToken,
) -> Result<reqwest::Response>
where
    R: RefreshesCredential + Sync + ?Sized,
    B: FnMut() -> F,
    F: Future<Output = Result<reqwest::RequestBuilder>>,
{
    let mut retried_after_rejection = false;
    loop {
        // Built ahead of the send so the bearer this attempt carries is known to the rejection
        // it may get: by the time a 401 lands, a sibling request may have refreshed the token,
        // and the backend must record the one that was rejected, not the replacement.
        let (client, http_request) = build().await?.build_split();
        let http_request = http_request.map_err(|error| transport_error(&error))?;
        let sent_authorization = http_request
            .headers()
            .get(reqwest::header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let sent = tokio::select! {
            biased;
            _ = cancellation.cancelled() => return Err(MekaError::Interrupted),
            sent = client.execute(http_request) => sent,
        };
        let response = sent.map_err(|error| transport_error(&error))?;
        let status = response.status();
        if !credential_was_rejected(status) {
            return Ok(response);
        }
        // Read ahead of the refresh, which may find nothing to mint a replacement with: what the
        // backend said of the token is then all there is to tell the person.
        let retry_after = meka_base::error::parse_retry_after(response.headers());
        let window_reset = meka_base::error::parse_window_reset(response.headers());
        let text = meka_base::error::read_whole_reply(response, retry_after, cancellation).await?;
        let rejection = meka_base::error::provider_http_error(
            status,
            &text,
            retry_after,
            request,
            window_reset,
        );
        if !retried_after_rejection
            && refresher
                .refresh_after_rejection(sent_authorization.as_deref(), &rejection)
                .await
        {
            retried_after_rejection = true;
            continue;
        }
        return Err(refresher.with_login_remedy(rejection));
    }
}

/// The error for a credential the backend rejected *after* the one refresh a rejection buys.
///
/// [`MekaError::AccountLoginSpent`], which names the remedy, because at this point the token was
/// minted moments ago and rejected anyway: the grant behind it is gone, and only signing in again
/// produces one the backend will take. The variant `oauth_refresh_error` answers a refused grant
/// with, so every surface words the two alike.
pub(crate) fn with_login_remedy(error: MekaError, account: &str) -> MekaError {
    match error {
        MekaError::Provider(message) => MekaError::AccountLoginSpent {
            account: account.to_string(),
            message,
        },
        other => other,
    }
}
/// Milliseconds since the Unix epoch, the unit [`oauth_needs_refresh`] and every stored
/// `expires_at` are in.
///
/// Clamped at zero for a clock before 1970 rather than propagating: every caller is asking "is
/// this token due", and a machine that far out of step has already answered yes.
pub(crate) fn now_epoch_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}
/// Whether a refresh that lost its swap should switch to what the row holds instead.
///
/// Two conditions, and both are about the request in hand rather than about write order.
///
/// It has to be the same *kind* of credential as the one the refresh minted (`refreshed`). A row
/// that held an OAuth token and now holds an API key is a profile somebody repurposed with
/// `meka account add --api-key-stdin`, not a token this refresh has been overtaken by, and a
/// subscription backend cannot authenticate with it at all.
///
/// And it has to be *live*. The winner may have stored a token and then sat idle past its
/// lifetime, so adopting on write order alone would authenticate this very request with a token
/// that is already dead, having thrown away the good one this refresh just minted. Neither
/// outcome writes to the row (what it holds is not this process's to change), so the only
/// question is which token to spend the turn on.
pub(crate) fn is_worth_adopting(refreshed: &AuthCredential, current: &AuthCredential) -> bool {
    match (refreshed, current) {
        (AuthCredential::ApiKey(_), AuthCredential::ApiKey(_)) => true,
        (
            AuthCredential::OAuthToken { .. },
            AuthCredential::OAuthToken {
                expires_at,
                refresh_token,
                ..
            },
        ) => !oauth_needs_refresh(*expires_at, refresh_token.is_some(), now_epoch_millis()),
        _ => false,
    }
}
/// Whether a credential re-read from the store may replace the one in memory before a refresh.
///
/// The row is normally at least as new as memory: the same token, or one a sibling process has
/// rotated to, and a refresh must derive from the newest so the issuer sees a live refresh token.
/// It is older in one case, a refresh in this process whose persist failed, and installing it
/// would spend a refresh token the issuer has already retired (`invalid_grant`) while the live one
/// sits in memory. Judged by expiry because that is the one field every refresh advances; an
/// unknown expiry on either side defers to the row.
pub(crate) fn row_is_at_least_as_new(memory: &AuthCredential, row: &AuthCredential) -> bool {
    match (memory, row) {
        (
            AuthCredential::OAuthToken {
                expires_at: Some(memory_expiry),
                ..
            },
            AuthCredential::OAuthToken {
                expires_at: Some(row_expiry),
                ..
            },
        ) => row_expiry >= memory_expiry,
        _ => true,
    }
}
/// How long a subscription's account read (usage, profile, role, statistics) may take, from
/// connecting to the end of its reply, before it is abandoned: the bound a refresh has, for the
/// same kind of small request to a well-known endpoint.
///
/// No stop reaches one: it answers a command, not a turn, and the screen's `/usage` and an editor
/// await it, so an endpoint that accepts the connection and then goes quiet would otherwise hold
/// the command for as long as the process lives.
///
/// It cannot usefully go below `CONNECT_TIMEOUT`, for the reason
/// [`meka_base::oauth::REFRESH_TIMEOUT`] gives: reqwest's per-request `timeout` runs from the start
/// of connecting, so a value under 30 seconds would abandon a connection the client is still
/// willing to spend 30 seconds establishing.
pub(crate) const ACCOUNT_READ_TIMEOUT: Duration = Duration::from_secs(30);
/// What an OAuth refresh-token exchange is made of. The request is the backend's, since each
/// official client words its body and its headers its own way; sending it, judging the answer and
/// asking again under another scope are the same act for every issuer.
pub(crate) struct RefreshExchange<'a, F> {
    /// The request that spends the grant, as the backend's official client sends it: a POST to the
    /// issuer's token endpoint that names the scope it is handed, and none for `None`.
    pub(crate) request: F,
    /// The scope each request names, in turn: the next goes out when the issuer refuses the one
    /// before as `invalid_scope`. `None` names no scope, which asks for the grant as it stands
    /// (RFC 6749 §6), and a backend whose client names none passes that alone.
    pub(crate) scopes: &'a [Option<String>],
    /// The account whose credential this is, named in the error so a user knows which one to log
    /// back in to.
    pub(crate) account: &'a str,
    /// The call site's own description of the request ("OAuth token refresh", "Codex OAuth token
    /// refresh"), so its messages do not all read alike.
    pub(crate) context: &'a str,
}
/// Whether a token endpoint's answer refuses the `scope` a request named: a 400 whose `error` is
/// `invalid_scope` (RFC 6749 §5.2), read as Claude Code 2.1.334 reads it, which takes an `error`
/// object's `type` for the code too.
fn is_invalid_scope(status: reqwest::StatusCode, body: &str) -> bool {
    if status != reqwest::StatusCode::BAD_REQUEST {
        return false;
    }
    let Ok(answer) = serde_json::from_str::<serde_json::Value>(body) else {
        return false;
    };
    let error = answer.get("error");
    let code = error
        .and_then(|error| error.as_str())
        .or_else(|| error?.get("type")?.as_str());
    code == Some("invalid_scope")
}
/// Spend a refresh token at an issuer's token endpoint and hand back its decoded response.
///
/// One copy for every subscription backend: send the grant, classify the answer, decode the
/// payload. The request differs, as each official client words it, and so does the payload
/// (Claude's issuer states `expires_in` and an account uuid, ChatGPT's states neither and has to be
/// read out of the JWTs, Google's states `expires_in` and no new refresh token), so those are the
/// two generic parameters. A hand-written copy of a classification per backend is a chance each
/// to get it wrong and a place each to remember when it changes. Every call site keeps a test of
/// its own even so, since each still has to prove it reaches this function at all.
///
/// Errors are classified where they belong rather than here: a call that got no answer through
/// [`meka_base::error::provider_transport_error`], and an answered one through
/// [`meka_base::error::oauth_refresh_error`], which is the function that knows a spent grant from
/// an unwell server.
///
/// One answer is not final: `invalid_scope` to a request the exchange has another scope to ask
/// after. The same refresh token goes out again under that scope, as the official client sends
/// it, which holds the refusal of a scope to leave the grant unspent.
pub(crate) async fn exchange_refresh_token<T, F>(exchange: RefreshExchange<'_, F>) -> Result<T>
where
    T: serde::de::DeserializeOwned,
    F: Fn(Option<&str>) -> reqwest::RequestBuilder,
{
    let mut scopes = exchange.scopes.iter();
    let mut scope = scopes.next().and_then(|scope| scope.as_deref());
    // Through the bounded reader like every other reply. The token nothing fires: the exchange is
    // bounded by `REFRESH_TIMEOUT` rather than by a turn's stop, for the reason that constant
    // gives.
    let never = tokio_util::sync::CancellationToken::new();
    // One bound over every request the exchange makes. Another process waits `REFRESH_TIMEOUT`
    // and a write for this credential's lock and then spends the refresh token itself, so a bound
    // of its own on each request would let a refresh that asks twice outlast that wait.
    let deadline = tokio::time::Instant::now() + meka_base::oauth::REFRESH_TIMEOUT;
    let (response, status) = loop {
        let response = (exchange.request)(scope)
            .timeout(deadline.saturating_duration_since(tokio::time::Instant::now()))
            .send()
            .await
            .map_err(|error| {
                // Retryable like any other call that got no answer. The grant's fate is the one
                // wrinkle, and `oauth_refresh_error` records why a possible replay is still the
                // better trade than ending a turn on a blip.
                meka_base::error::provider_transport_error(
                    &format!("{} request failed", exchange.context),
                    &error,
                    None,
                )
            })?;

        let status = response.status();
        if status.is_success() {
            break (response, status);
        }
        let retry_after = meka_base::error::parse_retry_after(response.headers());
        let body = meka_base::error::read_whole_reply(response, retry_after, &never)
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(
                    "failed to read the OAuth refresh error body for '{account}': {error}",
                    account = exchange.account
                );
                String::new()
            });
        if is_invalid_scope(status, &body)
            && let Some(next) = scopes.next()
        {
            tracing::info!(
                "the issuer refused the scope of the refresh for '{account}'; asking for the \
                 next",
                account = exchange.account
            );
            scope = next.as_deref();
            continue;
        }
        return Err(meka_base::error::oauth_refresh_error(
            &format!("{} failed", exchange.context),
            status,
            &body,
            retry_after,
            exchange.account,
        ));
    };

    let unreadable = |detail: String| {
        meka_base::error::oauth_refresh_error(
            &format!(
                "{context} failed to read the response",
                context = exchange.context
            ),
            status,
            &detail,
            None,
            exchange.account,
        )
    };
    let body = meka_base::error::read_whole_reply(response, None, &never)
        .await
        .map_err(|error| unreadable(error.to_string()))?;
    serde_json::from_str::<T>(&body).map_err(|error| unreadable(error.to_string()))
}
/// Persist a refreshed credential, and answer with the one that should actually be used.
///
/// A refresh is derived from the credential it read, so it may only replace *that* credential.
/// Where the row has moved on (another process refreshed first, or a `meka account login`
/// completed while this round trip was in flight) the stored value is newer than what this
/// refresh produced, and adopting it is both correct and what keeps the issuer's live token and the
/// database in agreement. A blind upsert leaves them disagreeing silently, and the symptom arrives
/// at the *next* launch as `invalid_grant` with nothing naming the cause.
///
/// A write that cannot be made at all is a warning rather than an error: the session in hand still
/// has a working token, and failing the turn over a persistence problem would be the worse trade.
///
/// `version` is the row's version as the refresh saw it when it re-read the row, or as
/// [`SubscriptionCredential::version_to_replace`] read it for one that could not; the swap replaces
/// the row only if it is still at that version.
pub(crate) async fn store_refreshed_credential(
    store: &TokenStore,
    account: &str,
    version: &str,
    refreshed: AuthCredential,
) -> AuthCredential {
    match store
        .replace_account_credential(account, version, &refreshed)
        .await
    {
        Ok(meka_store::CredentialWrite::Stored) => refreshed,
        // Adopted only when it is worth adopting: "newer" here means newer in *write order*, which
        // is neither "unexpired" nor "the same kind of credential". See [`is_worth_adopting`].
        Ok(meka_store::CredentialWrite::Superseded(current))
            if is_worth_adopting(&refreshed, &current.credential) =>
        {
            tracing::info!(
                "'{account}' was re-authenticated elsewhere while this refresh was in flight; adopting \
                 the stored credential"
            );
            current.credential
        }
        Ok(meka_store::CredentialWrite::Superseded(_)) => {
            tracing::warn!(
                "'{account}' was rewritten during this refresh with a credential this session cannot \
                 use; continuing on the refreshed token"
            );
            refreshed
        }
        // The account's credential was removed mid-refresh, which is `meka account remove` or a
        // `logout`. Writing this token back would resurrect an account the user just disconnected;
        // this process finishes its turn on what it has and the next launch asks for a login.
        Ok(meka_store::CredentialWrite::Gone) => {
            tracing::warn!(
                "'{account}' no longer has a stored credential; the refreshed token was not persisted"
            );
            refreshed
        }
        Err(error) => {
            tracing::warn!(
                "failed to persist the refreshed token for '{account}': {error}; the next \
                 launch will need `meka account login`"
            );
            refreshed
        }
    }
}

/// Which login a credential is of, as far as a process can tell: a digest of its refresh token.
/// Where the issuer rotates none, as Google does not, a refresh keeps it and another login changes
/// it, whichever process made that login. The digest and never the token: it is held for as long as
/// the process runs, only ever compared, and has no form a log could show.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct LoginMark(Option<[u8; 32]>);

impl LoginMark {
    /// The mark of the login `credential` is of. A credential with no refresh token is of no
    /// login a later one could be told from.
    pub(crate) fn of(credential: &AuthCredential) -> Self {
        use sha2::Digest as _;
        Self(match credential {
            AuthCredential::OAuthToken {
                refresh_token: Some(refresh_token),
                ..
            } => Some(sha2::Sha256::digest(refresh_token.as_bytes()).into()),
            AuthCredential::OAuthToken { .. } | AuthCredential::ApiKey(_) => None,
        })
    }
}

/// What a refresh is derived from: the grant to spend, and what the credential it replaces
/// records of its token.
pub(crate) struct RefreshGrant {
    /// The refresh token to spend.
    pub(crate) refresh_token: String,
    /// Whether the refresh answers the backend's rejection of the token, where otherwise its
    /// expiry has come due.
    pub(crate) after_rejection: bool,
    /// The account the credential names, which a refresh whose answer names none keeps.
    pub(crate) account_id: Option<String>,
    /// The scopes the credential records.
    pub(crate) scopes: Option<Vec<String>>,
}

/// What a subscription request authenticates with: the access token and, where the issuer names
/// one, the account it belongs to.
pub(crate) struct OAuthAccess {
    pub(crate) access_token: String,
    pub(crate) account_id: Option<String>,
}

/// A bearer the backend rejected, and what it answered the request that carried it.
#[derive(Clone)]
struct RejectedToken {
    access_token: String,
    /// The backend's words: the message of the error its answer was read as.
    said: String,
}

/// The credential half of a subscription backend: the live token, the gate that serializes
/// refreshes, the slot naming a token the backend rejected, and the row the token is kept on. One
/// machine for every subscription backend, which each supply the exchange that mints a replacement,
/// so a rule about when a token is refreshed, re-read, adopted or stored is written once and a race
/// closed here is closed for all of them.
pub(crate) struct SubscriptionCredential {
    /// What every request reads. Taken for the reads and writes themselves and never held across a
    /// database or network await: with its write lock as the refresh gate, an endpoint that goes
    /// silent would wedge every reader in the process, not just the task refreshing.
    credential: tokio::sync::RwLock<AuthCredential>,
    /// Serializes refreshes without blocking readers. Held across the database and network awaits
    /// a refresh performs; `credential` is not.
    refresh_gate: tokio::sync::Mutex<()>,
    /// The access token a request got a 401 for and what the backend said of it, read by every
    /// [`Self::ensure_valid`] until a refresh installs a replacement, or until the rejection has
    /// been told of a token there is nothing to refresh with.
    ///
    /// A rejection is the backend saying the stored expiry is wrong: the token was revoked, or its
    /// issuer shortened lifetimes. The expiry alone would keep presenting the dead token until it
    /// passed, which can be hours or, for an expiry Meka had to assume, a full lifetime. The
    /// token's identity rather than a flag, because a flag is spent by whichever read comes first:
    /// two requests rejected in the same window would leave one of them re-sending the dead bearer
    /// and failing with the login remedy while the other's refresh succeeds beside it. Recorded
    /// only when the bearer the rejected request carried is still the current one: a rejection
    /// that lands after its token was replaced is about a token that is gone, and writing it here
    /// would rotate the replacement for a rejection nothing made of it, or erase a live rejection
    /// of the replacement that another request just recorded.
    rejected: std::sync::Mutex<Option<RejectedToken>>,
    token_store: Option<Arc<TokenStore>>,
    /// The account the credential is stored under, so a refreshed token is written back to the
    /// right `account_credentials` row and a refusal names the login that fixes it.
    account: String,
    /// The backend's name, for the refusal of a credential that is not an OAuth token.
    backend: &'static str,
    /// See [`Self::held_to_its_login`].
    held_to_its_login: bool,
}

impl SubscriptionCredential {
    pub(crate) fn new(
        credential: AuthCredential,
        token_store: Option<Arc<TokenStore>>,
        account: String,
        backend: &'static str,
    ) -> Self {
        Self {
            credential: tokio::sync::RwLock::new(credential),
            refresh_gate: tokio::sync::Mutex::new(()),
            rejected: std::sync::Mutex::new(None),
            token_store,
            account,
            backend,
            held_to_its_login: false,
        }
    }

    /// The credential, held to the login it is of: where the account's row turns out to hold
    /// another login's, that one is refused with [`MekaError::AccountSignedInAgain`] rather than
    /// adopted, and never overwritten. For a backend that keeps something of the login beside the
    /// credential, which would go out under another identity's token, and whose issuer rotates no
    /// refresh token, which is how [`LoginMark`] tells one login from another.
    pub(crate) fn held_to_its_login(self) -> Self {
        Self {
            held_to_its_login: true,
            ..self
        }
    }

    /// Refuse `row`, what the account's row holds now, where this is held to a login and `row` is
    /// of another than `held` is.
    fn refuse_another_login(&self, held: &AuthCredential, row: &AuthCredential) -> Result<()> {
        if self.held_to_its_login && LoginMark::of(held) != LoginMark::of(row) {
            return Err(MekaError::AccountSignedInAgain {
                account: self.account.clone(),
            });
        }
        Ok(())
    }

    /// The account the credential is stored under.
    pub(crate) fn account(&self) -> &str {
        &self.account
    }

    /// Record that the backend rejected a bearer, and `rejection`, what it answered, so every
    /// read until a refresh replaces it refreshes instead of trusting the stored expiry.
    /// `sent_authorization` is the `Authorization` header the rejected request carried, which
    /// names the token rejected; a bearer that is no longer current records nothing, for the
    /// reason [`Self::rejected`] gives. Without it the current token is taken, which is right
    /// only while no refresh has landed in between.
    pub(crate) async fn note_rejected(
        &self,
        sent_authorization: Option<&str>,
        rejection: &MekaError,
    ) {
        let (current, refreshes) = match &*self.credential.read().await {
            AuthCredential::OAuthToken {
                access_token,
                refresh_token,
                ..
            } => (Some(access_token.clone()), refresh_token.is_some()),
            AuthCredential::ApiKey(_) => (None, false),
        };
        // Said only of a token there is a refresh for: one with none is not retried on anything
        // this process holds, and its rejection is the error the person reads next.
        if refreshes {
            tracing::warn!(
                "{backend} rejected the access token; refreshing it and retrying once",
                backend = self.backend
            );
        }
        let refused = match sent_authorization.and_then(|value| value.strip_prefix("Bearer ")) {
            Some(sent) if current.as_deref() != Some(sent) => return,
            Some(sent) => Some(sent.to_string()),
            None => current,
        };
        *meka_base::sync::lock(&self.rejected) = refused.map(|access_token| RejectedToken {
            access_token,
            said: match rejection {
                MekaError::Provider(message) => message.clone(),
                other => other.to_string(),
            },
        });
    }

    /// The row's credential, installed and returned, when the row has moved past `observed_version`
    /// to a live token other than the one this refresh set out from; `None` leaves the rejection
    /// to stand, and a row of another login is refused; see [`Self::held_to_its_login`].
    async fn adopt_a_row_moved_past(
        &self,
        store: &TokenStore,
        observed_version: Option<&str>,
        entry_access_token: &str,
    ) -> Result<Option<OAuthAccess>> {
        let latest = match store.load_account_credential_versioned(&self.account).await {
            Ok(Some(latest)) => latest,
            Ok(None) => return Ok(None),
            Err(error) => {
                tracing::warn!(
                    "failed to re-read the {backend} credential after a rejected refresh: {error}",
                    backend = self.backend
                );
                return Ok(None);
            }
        };
        if observed_version == Some(latest.version.as_str()) {
            return Ok(None);
        }
        self.refuse_another_login(&*self.credential.read().await, &latest.credential)?;
        let AuthCredential::OAuthToken {
            access_token,
            expires_at,
            refresh_token,
            account_id,
            ..
        } = &latest.credential
        else {
            return Ok(None);
        };
        if access_token == entry_access_token
            || oauth_needs_refresh(*expires_at, refresh_token.is_some(), now_epoch_millis())
        {
            return Ok(None);
        }
        tracing::info!(
            "adopting the {backend} credential another process refreshed",
            backend = self.backend
        );
        let access = OAuthAccess {
            access_token: access_token.clone(),
            account_id: account_id.clone(),
        };
        *self.credential.write().await = latest.credential;
        meka_base::sync::lock(&self.rejected).take();
        Ok(Some(access))
    }

    /// The version of the row `refreshed` is to replace, for a refresh whose re-read ahead of the
    /// exchange failed, read as the row stands now. Held to its login, the row is read whole and
    /// refused when it is another login's, stored while the exchange ran, which a swap on the
    /// version alone would write over. `None`, once warned about, for a row that is gone or cannot
    /// be read, which is left as it is.
    async fn version_to_replace(
        &self,
        store: &TokenStore,
        refreshed: &AuthCredential,
    ) -> Result<Option<String>> {
        let version = if self.held_to_its_login {
            match store.load_account_credential_versioned(&self.account).await {
                Ok(Some(row)) => {
                    self.refuse_another_login(refreshed, &row.credential)?;
                    Ok(Some(row.version))
                }
                Ok(None) => Ok(None),
                Err(error) => Err(error),
            }
        } else {
            store.account_credential_version(&self.account).await
        };
        let account = &self.account;
        match version {
            Ok(Some(version)) => Ok(Some(version)),
            Ok(None) => {
                tracing::warn!(
                    "'{account}' no longer has a stored credential; the refreshed token was not \
                     persisted"
                );
                Ok(None)
            }
            Err(error) => {
                tracing::warn!(
                    "failed to read the stored credential's version for '{account}': {error}; the \
                     next launch will need `meka account login`"
                );
                Ok(None)
            }
        }
    }

    fn not_oauth(&self) -> MekaError {
        MekaError::Provider(format!(
            "{} requires an OAuth token, not an API key",
            self.backend
        ))
    }

    /// The access token to send, refreshed first when it is due or was rejected, and refused
    /// instead of refreshed once the account's row is gone, or is another login's where this is
    /// held to one.
    ///
    /// A stalled refresh blocks only another refresh, and the bounded HTTP timeout ends even
    /// that. `refresh` is the backend's exchange: given the grant the credential holds, it mints
    /// the replacement.
    pub(crate) async fn ensure_valid<F, Fut>(&self, refresh: F) -> Result<OAuthAccess>
    where
        F: FnOnce(RefreshGrant) -> Fut,
        Fut: Future<Output = Result<AuthCredential>>,
    {
        // Compared, not consumed: the rejection stands until a refresh replaces the token it
        // names, so a second request carrying the same rejected bearer refreshes too instead of
        // finding a flag the first one spent.
        let refused = meka_base::sync::lock(&self.rejected).clone();
        let (rejected, entry_access_token) = {
            let credential = self.credential.read().await;
            let AuthCredential::OAuthToken {
                access_token,
                expires_at,
                refresh_token,
                account_id,
                ..
            } = &*credential
            else {
                return Err(self.not_oauth());
            };
            let rejected = refused
                .as_ref()
                .is_some_and(|refused| refused.access_token == *access_token);
            if !rejected
                && !oauth_needs_refresh(*expires_at, refresh_token.is_some(), now_epoch_millis())
            {
                return Ok(OAuthAccess {
                    access_token: access_token.clone(),
                    account_id: account_id.clone(),
                });
            }
            let entry_access_token = access_token.clone();
            drop(credential);
            (rejected, entry_access_token)
        };

        // Token expired or rejected: attempt refresh. Only refreshers queue here; readers are
        // untouched.
        let _refreshing = self.refresh_gate.lock().await;

        // And the same thing one layer out. `refresh_gate` is a `tokio::sync::Mutex`, so it
        // serializes the tasks in *this* process and says nothing about the Meka in the next
        // terminal, which is holding the same refresh token and is just as due. Bounded, and
        // advisory: the compare-and-swap on the write is what makes the outcome correct whether or
        // not this is held.
        let _across_processes = match &self.token_store {
            Some(store) => meka_store::await_credential_lock(store, &self.account).await,
            None => None,
        };

        // Re-read the latest credential from the store. Refresh tokens rotate on each successful
        // refresh, and a sibling Meka process may have rotated this one since startup; without
        // the re-read a stale refresh token is posted and the issuer rejects it with
        // `invalid_grant`.
        //
        // The store call is awaited with no credential lock held, and the result installed under a
        // write lock that spans an assignment and nothing else.
        //
        // Installed only when it is at least as new as what memory holds. The row is behind in one
        // case, a refresh in this process whose persist failed: adopting it would spend a refresh
        // token the issuer has already retired while the live one sits here. The row's version is
        // kept either way: the refresh below replaces the row on it, so a stale row catches up.
        // A row of another login is refused ahead of that, whichever of the two is newer: taken for
        // a stale one, it would be written over with a token of the login it replaced.
        let mut observed_version = None;
        let mut row_is_gone = false;
        if let Some(store) = &self.token_store {
            match store.load_account_credential_versioned(&self.account).await {
                Ok(Some(latest)) => {
                    let meka_store::StoredCredential {
                        credential: latest,
                        version,
                    } = latest;
                    observed_version = Some(version);
                    let mut credential = self.credential.write().await;
                    self.refuse_another_login(&credential, &latest)?;
                    if row_is_at_least_as_new(&credential, &latest) {
                        *credential = latest;
                    }
                }
                Ok(None) => row_is_gone = true,
                Err(error) => {
                    tracing::warn!(
                        "failed to re-read the {backend} credential before refresh: {error}",
                        backend = self.backend
                    );
                }
            }
        }

        // Double-check after the DB re-read: another task or process may have already rotated and
        // persisted a new access token that is still valid.
        let derived_from = {
            let credential = self.credential.read().await;
            if let AuthCredential::OAuthToken {
                access_token,
                expires_at,
                refresh_token,
                account_id,
                ..
            } = &*credential
            {
                // After a rejection the expiry is not trusted, but a token that is not the rejected
                // one is: a sibling process may already have rotated past it.
                let usable = if rejected {
                    *access_token != entry_access_token
                } else {
                    !oauth_needs_refresh(*expires_at, refresh_token.is_some(), now_epoch_millis())
                };
                if usable {
                    return Ok(OAuthAccess {
                        access_token: access_token.clone(),
                        account_id: account_id.clone(),
                    });
                }
            }
            credential.clone()
        };
        // A provider holding a store is built from the account's row, so a row gone now is an
        // account renamed or removed since, by any door of any process. The issuer retires the
        // refresh token a refresh presents, and with no row under this name to store the
        // replacement in, a renamed account's row would be left holding the spent one.
        if row_is_gone {
            return Err(MekaError::AccountCredentialGone {
                account: self.account.clone(),
            });
        }
        // With nothing to refresh with, a rejected or expired token has one remedy, which every
        // exit from the refresh path names. A rejected one is told in the backend's own words:
        // revoked, expired and mistyped are told apart there and nowhere here.
        let AuthCredential::OAuthToken {
            refresh_token: Some(refresh_token),
            account_id,
            scopes,
            ..
        } = derived_from
        else {
            let message = match refused {
                Some(refused) if rejected => {
                    // Told once: whether the token is still dead is the backend's to say, so
                    // the next request presents it again rather than repeat an answer nothing
                    // here can renew.
                    let mut held = meka_base::sync::lock(&self.rejected);
                    if held
                        .as_ref()
                        .is_some_and(|held| held.access_token == refused.access_token)
                    {
                        held.take();
                    }
                    drop(held);
                    refused.said
                }
                _ => "OAuth access token expired and no refresh token available".to_string(),
            };
            return Err(MekaError::AccountLoginSpent {
                account: self.account.clone(),
                message,
            });
        };
        let grant = RefreshGrant {
            refresh_token,
            after_rejection: rejected,
            account_id,
            scopes,
        };

        let refreshed = match refresh(grant).await {
            Ok(refreshed) => refreshed,
            Err(error) => {
                // The issuer rejected the grant. A sibling process may have spent it first and
                // stored what it got: adopted when the row has moved past what this refresh was
                // derived from, so one refresh token spent twice costs a round trip, not the
                // login.
                if let Some(store) = &self.token_store
                    && let Some(access) = self
                        .adopt_a_row_moved_past(
                            store,
                            observed_version.as_deref(),
                            &entry_access_token,
                        )
                        .await?
                {
                    return Ok(access);
                }
                return Err(error);
            }
        };

        // A refresh rotates the refresh token, so the one in the database is now dead, but only
        // if the database still holds the one this was derived from. Where it does not, what comes
        // back is the newer credential to use instead of this one.
        let new_credential = match &self.token_store {
            Some(store) => {
                let version = match observed_version {
                    Some(version) => Some(version),
                    None => self.version_to_replace(store, &refreshed).await?,
                };
                match version {
                    Some(version) => {
                        let current = store_refreshed_credential(
                            store,
                            &self.account,
                            &version,
                            refreshed.clone(),
                        )
                        .await;
                        self.refuse_another_login(&refreshed, &current)?;
                        current
                    }
                    None => refreshed,
                }
            }
            None => refreshed,
        };

        // Re-checked, because `new_credential` need not be the one this refresh minted: a swap the
        // row has moved past hands back what the row holds instead, and the check at the top of
        // this function saw the credential as it was on entry.
        //
        // Unreachable as things stand (`store_refreshed_credential` adopts only a credential of
        // the same kind this refresh was derived from, and that is an `OAuthToken` on every path
        // that reaches here), and kept for what it costs if that stops being true: an API key in
        // a bearer header on an endpoint that does not take one, which is the shape refused at
        // the top of this function.
        let AuthCredential::OAuthToken {
            access_token,
            account_id,
            ..
        } = &new_credential
        else {
            return Err(self.not_oauth());
        };
        let access = OAuthAccess {
            access_token: access_token.clone(),
            account_id: account_id.clone(),
        };

        *self.credential.write().await = new_credential;
        // The rejected token is gone, whatever the issuer minted; a rejection of the replacement is
        // recorded afresh by the request that meets it.
        meka_base::sync::lock(&self.rejected).take();
        Ok(access)
    }
}

/// An endpoint that stops answering, for the tests of every request [`ACCOUNT_READ_TIMEOUT`]
/// bounds, and one that answers from a script, for the tests of what a request says.
#[cfg(test)]
pub(crate) mod testing {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// What a backend answers a bearer it rejects, for a test that turns on the rejection and
    /// not on its words.
    pub(crate) fn rejection() -> meka_base::error::MekaError {
        meka_base::error::MekaError::Provider("rejected".to_string())
    }

    /// An endpoint that answers each request with the next of its scripted answers and keeps what
    /// every request said.
    pub(crate) struct ScriptedEndpoint {
        /// The endpoint's origin, `http://127.0.0.1:<port>`.
        pub(crate) base_url: String,
        requests: Arc<Mutex<Vec<ReceivedRequest>>>,
        peer: tokio::task::JoinHandle<()>,
    }

    /// One request a [`ScriptedEndpoint`] was sent.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) struct ReceivedRequest {
        /// The method and the path, `POST /token`.
        pub(crate) line: String,
        /// Every header but `host` and `content-length`, as sent and in the order sent.
        pub(crate) headers: Vec<(String, String)>,
        /// The body as text, read out of its gzip where the request states one.
        pub(crate) body: String,
    }

    impl ScriptedEndpoint {
        /// An endpoint that answers one request with each of `answers`, a status line and a JSON
        /// body, in the order the requests arrive, and a request past the last of them with a 500.
        pub(crate) async fn answering(answers: &[(&str, &str)]) -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind");
            let base_url = format!("http://{}", listener.local_addr().expect("address"));
            let answers: Vec<(String, String)> = answers
                .iter()
                .map(|(status_line, body)| (status_line.to_string(), body.to_string()))
                .collect();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let peer = tokio::spawn({
                let requests = requests.clone();
                async move {
                    loop {
                        let (mut socket, _) = listener.accept().await.expect("accept");
                        let mut request = Vec::new();
                        let mut chunk = [0u8; 1024];
                        let received = loop {
                            match socket.read(&mut chunk).await {
                                Ok(0) | Err(_) => break None,
                                Ok(read) => request.extend_from_slice(&chunk[..read]),
                            }
                            let Some(head_end) =
                                request.windows(4).position(|window| window == b"\r\n\r\n")
                            else {
                                continue;
                            };
                            let head = String::from_utf8_lossy(&request[..head_end]).to_string();
                            let mut lines = head.split("\r\n");
                            let line = lines
                                .next()
                                .and_then(|line| line.rsplit_once(' '))
                                .map(|(line, _version)| line.to_string())
                                .expect("a request line");
                            let all: Vec<(String, String)> = lines
                                .filter_map(|line| line.split_once(": "))
                                .map(|(name, value)| (name.to_string(), value.to_string()))
                                .collect();
                            let length = all
                                .iter()
                                .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                                .and_then(|(_, length)| length.parse::<usize>().ok())
                                .unwrap_or(0);
                            let body_start = head_end + 4;
                            if request.len() >= body_start + length {
                                let body = &request[body_start..body_start + length];
                                let gzipped = all.iter().any(|(name, value)| {
                                    name.eq_ignore_ascii_case("content-encoding") && value == "gzip"
                                });
                                let body = if gzipped {
                                    let mut plain = Vec::new();
                                    std::io::Read::read_to_end(
                                        &mut flate2::read::GzDecoder::new(body),
                                        &mut plain,
                                    )
                                    .expect("a gzipped body");
                                    plain
                                } else {
                                    body.to_vec()
                                };
                                break Some(ReceivedRequest {
                                    line,
                                    headers: all
                                        .into_iter()
                                        .filter(|(name, _)| {
                                            !name.eq_ignore_ascii_case("host")
                                                && !name.eq_ignore_ascii_case("content-length")
                                        })
                                        .collect(),
                                    body: String::from_utf8_lossy(&body).to_string(),
                                });
                            }
                        };
                        let Some(received) = received else {
                            continue;
                        };
                        let index = {
                            let mut requests = requests.lock().expect("lock");
                            requests.push(received);
                            requests.len() - 1
                        };
                        let (status_line, answer) = answers.get(index).cloned().unwrap_or((
                            "500 Internal Server Error".to_string(),
                            r#"{"error":"unscripted"}"#.to_string(),
                        ));
                        let response = format!(
                            "HTTP/1.1 {status_line}\r\ncontent-type: application/json\r\ncontent-length: \
                             {}\r\nconnection: close\r\n\r\n{answer}",
                            answer.len()
                        );
                        socket
                            .write_all(response.as_bytes())
                            .await
                            .expect("answer the request");
                    }
                }
            });
            Self {
                base_url,
                requests,
                peer,
            }
        }

        /// The endpoint as a token endpoint's URL.
        pub(crate) fn token_url(&self) -> String {
            format!("{}/token", self.base_url)
        }

        /// Every request so far, in the order they arrived.
        pub(crate) fn requests(&self) -> Vec<ReceivedRequest> {
            self.requests.lock().expect("lock").clone()
        }

        /// The body of every request so far.
        pub(crate) fn bodies(&self) -> Vec<String> {
            self.requests()
                .into_iter()
                .map(|request| request.body)
                .collect()
        }

        /// The `scope` each request so far named, `None` for one that named none.
        pub(crate) fn scopes(&self) -> Vec<Option<String>> {
            self.bodies()
                .iter()
                .map(|body| {
                    serde_json::from_str::<serde_json::Value>(body)
                        .expect("a JSON body")
                        .get("scope")
                        .and_then(|scope| scope.as_str())
                        .map(str::to_string)
                })
                .collect()
        }
    }

    impl Drop for ScriptedEndpoint {
        fn drop(&mut self) {
            self.peer.abort();
        }
    }

    /// A local endpoint that answers its first requests, then accepts one more and never answers
    /// it, which is what a proxy that takes the connection and goes quiet looks like.
    pub(crate) struct SilentEndpoint {
        /// The endpoint's origin, `http://127.0.0.1:<port>`.
        pub(crate) base_url: String,
        unanswered: tokio::sync::oneshot::Receiver<()>,
        peer: tokio::task::JoinHandle<()>,
    }

    impl SilentEndpoint {
        /// An endpoint that answers one request with each of `answers`, a JSON body under a 200,
        /// in the order the requests arrive, and holds the next one open in silence. An answered
        /// request is one without a body.
        pub(crate) async fn after(answers: &[&str]) -> Self {
            let answers: Vec<(std::time::Duration, &str, &str)> = answers
                .iter()
                .map(|body| (std::time::Duration::ZERO, "200 OK", *body))
                .collect();
            Self::after_each(&answers).await
        }

        /// An endpoint that takes `wait` over its first request, answers it with `status_line`
        /// and `body`, and holds the next one open in silence.
        pub(crate) async fn after_taking(
            wait: std::time::Duration,
            status_line: &str,
            body: &str,
        ) -> Self {
            Self::after_each(&[(wait, status_line, body)]).await
        }

        async fn after_each(answers: &[(std::time::Duration, &str, &str)]) -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind");
            let base_url = format!("http://{}", listener.local_addr().expect("address"));
            let answers: Arc<Vec<(std::time::Duration, String)>> = Arc::new(
                answers
                    .iter()
                    .map(|(wait, status_line, body)| {
                        (
                            *wait,
                            format!(
                                "HTTP/1.1 {status_line}\r\ncontent-type: \
                                 application/json\r\ncontent-length: {}\r\n\r\n{body}",
                                body.len()
                            ),
                        )
                    })
                    .collect(),
            );
            let (reached, unanswered) = tokio::sync::oneshot::channel();
            let reached = Arc::new(Mutex::new(Some(reached)));
            let seen = Arc::new(AtomicUsize::new(0));
            let peer = tokio::spawn(async move {
                loop {
                    let (mut socket, _) = listener.accept().await.expect("accept");
                    tokio::spawn({
                        let answers = answers.clone();
                        let reached = reached.clone();
                        let seen = seen.clone();
                        async move {
                            loop {
                                let mut head = Vec::new();
                                let mut chunk = [0u8; 1024];
                                while !head.windows(4).any(|window| window == b"\r\n\r\n") {
                                    match socket.read(&mut chunk).await {
                                        Ok(0) | Err(_) => return,
                                        Ok(read) => head.extend_from_slice(&chunk[..read]),
                                    }
                                }
                                match answers.get(seen.fetch_add(1, Ordering::SeqCst)) {
                                    Some((wait, answer)) => {
                                        tokio::time::sleep(*wait).await;
                                        socket
                                            .write_all(answer.as_bytes())
                                            .await
                                            .expect("answer the request");
                                    }
                                    None => {
                                        if let Some(reached) = reached.lock().expect("lock").take()
                                        {
                                            reached.send(()).expect("the test is waiting");
                                        }
                                        std::future::pending::<()>().await;
                                    }
                                }
                            }
                        }
                    });
                }
            });
            Self {
                base_url,
                unanswered,
                peer,
            }
        }

        /// What `call` comes to once its request sits unanswered.
        ///
        /// The clock is paused only then, so it runs to the next timer at once: a call that bounds
        /// its request ends on that bound, and one that does not is still waiting when the hour
        /// here runs out. Paused any earlier, the clock would run while the connection is still
        /// being made and end the call on its connect timeout, whether it bounds the request or
        /// not.
        pub(crate) async fn outcome_of<T>(self, call: impl Future<Output = T>) -> T {
            let Self {
                unanswered, peer, ..
            } = self;
            tokio::pin!(call);
            tokio::select! {
                biased;
                reached = unanswered => reached.expect("the endpoint is still up"),
                _ = &mut call => panic!("the call ended before the endpoint went silent"),
            }
            tokio::time::pause();
            let outcome = tokio::time::timeout(std::time::Duration::from_secs(60 * 60), call)
                .await
                .expect("a request nobody answers must end on its own timeout");
            peer.abort();
            outcome
        }
    }
}

#[cfg(test)]
mod tests;
