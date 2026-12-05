mod inference;

pub(crate) use inference::generate;
pub use inference::models;

use std::{
    io::{Read as _, Write as _},
    net::{TcpListener, TcpStream},
    sync::atomic::AtomicBool,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::{
    digest,
    rand::{SecureRandom as _, SystemRandom},
    signature,
};
use serde::{Deserialize, Serialize};
use ureq::http::Response;
use url::Url;

use super::{AiError, Body, Client, ErrorCategory, check_cancelled, http_error, read_json};

pub(super) const ISSUER: &str = "https://auth.openai.com";
const AUTHORIZE: &str = "/api/accounts/authorize";
const TOKEN: &str = "/api/accounts/oauth/token";
const REVOKE: &str = "/api/accounts/oauth/revoke";
const JWKS: &str = "/.well-known/jwks.json";
const PATH: &str = "/auth/callback";
const RESOURCE: &str = "https://api.openai.com/v1";
const DYNAMIC: &str = "dynamic_agent_client";
const SCOPES: &str =
    "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
const CALLBACK_TIMEOUT: Duration = Duration::from_secs(180);
const MAX_CALLBACK: usize = 16 * 1024;
const REVOKE_RETRY: Duration = Duration::from_millis(400);

#[derive(Clone, Serialize, Deserialize)]
pub struct Account {
    pub email: String,
    pub issuer: String,
    pub subject: String,
    pub client_id: String,
    pub ext_agent_host_id: String,
    #[serde(flatten)]
    tokens: Option<Tokens>,
}

impl Account {
    pub fn signed_in(&self) -> bool {
        self.tokens.is_some()
    }

    pub fn permits_inference(&self) -> bool {
        self.tokens
            .as_ref()
            .is_some_and(|tokens| tokens.permits_inference())
    }

    pub fn clear_session(&mut self) {
        self.tokens = None;
    }

    pub fn access_token(&self) -> Result<&str, AiError> {
        self.tokens
            .as_ref()
            .filter(|tokens| tokens.permits_inference() && tokens.expires_at() > unix_now())
            .map(|tokens| tokens.access_token.as_str())
            .ok_or_else(|| ErrorCategory::Authentication.into())
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn for_test() -> Self {
        Self {
            email: "test@example.invalid".into(),
            issuer: ISSUER.into(),
            subject: "test-user".into(),
            client_id: "oaiapp_test".into(),
            ext_agent_host_id: "urn:uuid:591a10d6-8369-4a68-b081-c54bdf1554ad".into(),
            tokens: Some(Tokens {
                id_token: None,
                access_token: "test-token".into(),
                refresh_token: Some("test-refresh".into()),
                token_type: "Bearer".into(),
                expires_in: 3600,
                saved_at: unix_now(),
                scopes: SCOPES.split_whitespace().map(str::to_owned).collect(),
                earliest_refresh_at: None,
            }),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Tokens {
    id_token: Option<String>,
    access_token: String,
    refresh_token: Option<String>,
    token_type: String,
    expires_in: u64,
    saved_at: u64,
    scopes: Vec<String>,
    earliest_refresh_at: Option<u64>,
}

impl Tokens {
    fn has_scopes(&self, scopes: &[&str]) -> bool {
        scopes
            .iter()
            .all(|scope| self.scopes.iter().any(|candidate| candidate == scope))
    }

    fn permits_inference(&self) -> bool {
        self.has_scopes(&[
            "openid",
            "profile",
            "email",
            "offline_access",
            "resource.invoke",
            "chatgpt.tokens.use.direct",
        ]) && self.refresh_token.is_some()
    }

    fn expires_at(&self) -> u64 {
        self.saved_at.saturating_add(self.expires_in)
    }
}

pub struct SignIn {
    listener: TcpListener,
    address: String,
    redirect: String,
    host_id: String,
    state: String,
    nonce: String,
    verifier: String,
    previous: Option<Account>,
    authorization: Url,
    deadline: Instant,
}

impl SignIn {
    pub fn start(
        host_id: &str,
        previous: Option<Account>,
        reconsent: bool,
    ) -> Result<Self, AiError> {
        if previous.as_ref().is_some_and(|previous| {
            previous.ext_agent_host_id != host_id
                || previous.issuer != ISSUER
                || !issued_client(&previous.client_id)
        }) {
            return Err(ErrorCategory::Authentication.into());
        }
        if reconsent && previous.is_none() {
            return Err(ErrorCategory::Authentication.into());
        }
        let listener = TcpListener::bind("127.0.0.1:0").map_err(|_| ErrorCategory::Connection)?;
        listener
            .set_nonblocking(true)
            .map_err(|_| ErrorCategory::Connection)?;
        let address = listener
            .local_addr()
            .map_err(|_| ErrorCategory::Connection)?
            .to_string();
        let redirect = format!("http://{address}{PATH}");
        let state = random_secret()?;
        let nonce = random_secret()?;
        let verifier = random_secret()?;
        let challenge =
            URL_SAFE_NO_PAD.encode(digest::digest(&digest::SHA256, verifier.as_bytes()));
        let mut authorization = Url::parse(&format!("{ISSUER}{AUTHORIZE}"))
            .map_err(|_| ErrorCategory::InvalidResponse)?;
        let mut query = authorization.query_pairs_mut();
        query.extend_pairs([
            (
                "client_id",
                previous
                    .as_ref()
                    .map_or(DYNAMIC, |account| &account.client_id),
            ),
            ("ext_agent_host_id", host_id),
            ("redirect_uri", &redirect),
            ("scope", SCOPES),
            ("resource", RESOURCE),
            ("response_type", "code"),
            ("state", &state),
            ("nonce", &nonce),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
        ]);
        if let Some(previous) = &previous {
            if let Some(hint) = previous
                .tokens
                .as_ref()
                .and_then(|tokens| tokens.id_token.as_deref())
            {
                query.append_pair("id_token_hint", hint);
            }
        } else {
            query.append_pair("agent_name_hint", "Ryft");
        }
        if reconsent {
            query.append_pair("prompt", "consent");
        }
        drop(query);
        Ok(Self {
            listener,
            address,
            redirect,
            host_id: host_id.to_owned(),
            state,
            nonce,
            verifier,
            previous,
            authorization,
            deadline: Instant::now() + CALLBACK_TIMEOUT,
        })
    }

    pub fn authorization_url(&self) -> &str {
        self.authorization.as_str()
    }

    pub fn finish(self, client: &Client, cancelled: &AtomicBool) -> Result<Account, AiError> {
        let Grant { code, client_id } = self.wait_callback(cancelled)?;
        let tokens = token_request(
            client,
            &[
                ("grant_type", "authorization_code"),
                ("client_id", &client_id),
                ("code", &code),
                ("code_verifier", &self.verifier),
                ("redirect_uri", &self.redirect),
                ("resource", RESOURCE),
            ],
            cancelled,
        )?
        .into_tokens(None)?;
        if !tokens.has_scopes(&["openid", "profile", "email"]) {
            return Err(ErrorCategory::Authentication.into());
        }
        let id_token = tokens
            .id_token
            .as_deref()
            .ok_or(ErrorCategory::Authentication)?;
        let mut response = auth_request(client.agent.get(client.auth_url(JWKS)).call(), cancelled)?;
        let keys: KeySet = read_json(response.body_mut(), cancelled)?;
        let identity = validate_id_token(id_token, &keys, &client_id, &self.nonce, unix_now())?;
        if self
            .previous
            .as_ref()
            .is_some_and(|previous| previous.subject != identity.sub)
        {
            return Err(ErrorCategory::Authentication.into());
        }
        Ok(Account {
            email: identity.email,
            issuer: identity.iss,
            subject: identity.sub,
            client_id,
            ext_agent_host_id: self.host_id,
            tokens: Some(tokens),
        })
    }

    fn wait_callback(&self, cancelled: &AtomicBool) -> Result<Grant, AiError> {
        loop {
            check_cancelled(cancelled)?;
            if Instant::now() >= self.deadline {
                return Err(ErrorCategory::Timeout.into());
            }
            match self.listener.accept() {
                Ok((mut stream, _)) => {
                    let callback = read_callback(&mut stream, self.deadline, cancelled)
                        .and_then(|request| self.parse_callback(&request));
                    let mut reply = || -> std::io::Result<()> {
                        stream.set_write_timeout(Some(Duration::from_millis(100)))?;
                        let (status, page) = callback_page(callback.as_ref());
                        write!(
                            stream,
                            "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Security-Policy: default-src 'none'; style-src 'unsafe-inline'\r\nCache-Control: no-store\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{page}",
                            page.len()
                        )
                    };
                    // Closing the browser must not invalidate an authenticated callback.
                    drop(reply());
                    if let Some(callback) = callback {
                        check_cancelled(cancelled)?;
                        return callback;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(20));
                }
                Err(_) => return Err(ErrorCategory::Connection.into()),
            }
        }
    }

    fn parse_callback(&self, request: &str) -> Option<Result<Grant, AiError>> {
        let mut lines = request.split("\r\n");
        let mut first = lines.next()?.split(' ');
        if first.next()? != "GET" {
            return None;
        }
        let target = first.next()?;
        if !matches!(first.next()?, "HTTP/1.1" | "HTTP/1.0") || first.next().is_some() {
            return None;
        }
        let mut host = lines
            .take_while(|line| !line.is_empty())
            .filter_map(|line| {
                let (key, value) = line.split_once(':')?;
                key.eq_ignore_ascii_case("Host").then(|| value.trim())
            });
        if host.next()? != self.address
            || host.next().is_some()
            || target.split_once('?')?.0 != PATH
        {
            return None;
        }
        let url = Url::parse(&format!("http://{}{target}", self.address)).ok()?;
        if url.fragment().is_some() {
            return None;
        }
        let mut state = None;
        let mut code = None;
        let mut client = None;
        let mut error = None;
        for (key, value) in url.query_pairs() {
            let field = match key.as_ref() {
                "state" => &mut state,
                "code" => &mut code,
                "client_id" => &mut client,
                "error" => &mut error,
                _ => continue,
            };
            if field.replace(value).is_some() {
                return None;
            }
        }
        if state.as_deref() != Some(self.state.as_str()) {
            return None;
        }
        let grant = || {
            if error.is_some() {
                return Err(ErrorCategory::Permission.into());
            }
            let client_id = match &self.previous {
                Some(previous) if client.as_deref().is_none_or(|id| id == previous.client_id) => {
                    previous.client_id.clone()
                }
                Some(_) => return Err(ErrorCategory::Authentication.into()),
                None => client
                    .filter(|id| issued_client(id))
                    .ok_or(ErrorCategory::InvalidResponse)?
                    .into_owned(),
            };
            let code = code
                .filter(|code| valid_token(code))
                .ok_or(ErrorCategory::InvalidResponse)?
                .into_owned();
            Ok(Grant { code, client_id })
        };
        Some(grant())
    }
}

struct Grant {
    code: String,
    client_id: String,
}

/// The browser's view of a callback. Ryft exchanges the code only after this
/// reply, so an accepted callback can't promise the sign-in succeeded.
fn callback_page(callback: Option<&Result<Grant, AiError>>) -> (&'static str, String) {
    let (status, state, label, title, message) = match callback {
        Some(Ok(_)) => (
            "200 OK",
            "",
            "Approved in ChatGPT",
            "Return to Ryft",
            "Ryft is finishing your sign-in. You can close this tab.",
        ),
        Some(Err(_)) => (
            "200 OK",
            "failed",
            "Sign-in didn’t complete",
            "Return to Ryft",
            "ChatGPT didn’t grant access. Close this tab and try again from Ryft.",
        ),
        None => (
            "400 Bad Request",
            "failed",
            "Link not valid",
            "This sign-in link isn’t valid",
            "Start signing in to ChatGPT again from Ryft.",
        ),
    };
    let page = include_str!("chatgpt/callback.html")
        .replace("{{state}}", state)
        .replace("{{status}}", label)
        .replace("{{title}}", title)
        .replace("{{message}}", message);
    (status, page)
}

fn read_callback(
    stream: &mut TcpStream,
    deadline: Instant,
    cancelled: &AtomicBool,
) -> Option<String> {
    let deadline = deadline.min(Instant::now() + Duration::from_secs(2));
    stream
        .set_read_timeout(Some(Duration::from_millis(100)))
        .ok()?;
    let mut bytes = Vec::new();
    let mut buffer = [0; 2048];
    while Instant::now() < deadline && check_cancelled(cancelled).is_ok() {
        match stream.read(&mut buffer) {
            Ok(0) => return None,
            Ok(count) if bytes.len() + count <= MAX_CALLBACK => {
                bytes.extend_from_slice(&buffer[..count]);
                if let Some(end) = bytes.windows(4).position(|chunk| chunk == b"\r\n\r\n") {
                    bytes.truncate(end);
                    return String::from_utf8(bytes).ok();
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) => {}
            _ => return None,
        }
    }
    None
}

fn random_secret() -> Result<String, AiError> {
    let mut bytes = [0u8; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| ErrorCategory::InvalidResponse)?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn valid_token(token: &str) -> bool {
    !token.is_empty() && token.bytes().all(|byte| byte.is_ascii_graphic())
}

fn issued_client(client: &str) -> bool {
    client.len() <= 256
        && client.starts_with("oaiapp_")
        && client[7..]
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        && client.len() > 7
}

#[derive(Deserialize)]
struct TokenReply {
    id_token: Option<String>,
    access_token: String,
    refresh_token: Option<String>,
    token_type: String,
    expires_in: u64,
    scope: Option<String>,
    earliest_refresh_at: Option<u64>,
}

impl TokenReply {
    fn into_tokens(self, previous: Option<&Tokens>) -> Result<Tokens, AiError> {
        if !self.token_type.eq_ignore_ascii_case("bearer")
            || self.expires_in == 0
            || !valid_token(&self.access_token)
            || self
                .refresh_token
                .as_ref()
                .is_some_and(|token| !valid_token(token))
            || self
                .id_token
                .as_ref()
                .is_some_and(|token| !valid_token(token))
            || (previous.is_some() && self.refresh_token.is_none())
        {
            return Err(ErrorCategory::InvalidResponse.into());
        }
        Ok(Tokens {
            id_token: previous.map_or(self.id_token, |old| old.id_token.clone()),
            access_token: self.access_token,
            refresh_token: self.refresh_token,
            token_type: self.token_type,
            expires_in: self.expires_in,
            saved_at: unix_now(),
            scopes: self.scope.map_or_else(
                || previous.map_or_else(Vec::new, |old| old.scopes.clone()),
                |scope| scope.split_ascii_whitespace().map(str::to_owned).collect(),
            ),
            earliest_refresh_at: self.earliest_refresh_at,
        })
    }
}

fn token_request(
    client: &Client,
    params: &[(&str, &str)],
    cancelled: &AtomicBool,
) -> Result<TokenReply, AiError> {
    check_cancelled(cancelled)?;
    let result = client
        .agent
        .post(client.auth_url(TOKEN))
        .send_form(params.iter().copied());
    let mut response = auth_request(result, cancelled)?;
    read_json(response.body_mut(), cancelled)
}

pub fn refresh_if_needed(
    client: &Client,
    account: &mut Account,
    cancelled: &AtomicBool,
) -> Result<bool, AiError> {
    check_cancelled(cancelled)?;
    let Some(tokens) = &account.tokens else {
        return Err(ErrorCategory::Authentication.into());
    };
    if !tokens.permits_inference() {
        return Err(ErrorCategory::Permission.into());
    }
    if tokens.expires_at() > unix_now().saturating_add(60) {
        return Ok(false);
    }
    let refresh = tokens
        .refresh_token
        .as_deref()
        .ok_or(ErrorCategory::Authentication)?;
    let response = token_request(
        client,
        &[
            ("grant_type", "refresh_token"),
            ("client_id", &account.client_id),
            ("refresh_token", refresh),
            ("resource", RESOURCE),
        ],
        // Once a refresh has started, retain a rotated credential even if
        // its triggering request is cancelled before the response arrives.
        &AtomicBool::new(false),
    );
    match response {
        Ok(reply) => {
            account.tokens = Some(reply.into_tokens(Some(tokens))?);
            Ok(true)
        }
        Err(error) => {
            if matches!(
                error.provider_code,
                Some(
                    "invalid_grant"
                        | "invalid_refresh_token"
                        | "token_expired"
                        | "refresh_token_expired"
                        | "refresh_token_invalidated"
                        | "refresh_token_reused"
                )
            ) {
                account.clear_session();
            }
            Err(error)
        }
    }
}

/// A caller must stop using the session even when remote revocation fails.
pub fn revoke(client: &Client, account: &Account) -> Result<(), AiError> {
    let Some(token) = account
        .tokens
        .as_ref()
        .and_then(|tokens| tokens.refresh_token.as_deref())
    else {
        return Ok(());
    };
    let cancelled = AtomicBool::new(false);
    let request = || {
        auth_request(
            client.agent.post(client.auth_url(REVOKE)).send_form([
                ("token", token),
                ("token_type_hint", "refresh_token"),
                ("client_id", &account.client_id),
            ]),
            &cancelled,
        )
        .map(|_| ())
    };
    match request() {
        Err(error)
            if matches!(
                error.category,
                ErrorCategory::Connection | ErrorCategory::Timeout | ErrorCategory::Unavailable
            ) =>
        {
            thread::sleep(REVOKE_RETRY);
            request()
        }
        result => result,
    }
}

#[derive(Deserialize)]
struct AuthError {
    error: String,
}

fn auth_request(
    result: Result<Response<Body>, ureq::Error>,
    cancelled: &AtomicBool,
) -> Result<Response<Body>, AiError> {
    check_cancelled(cancelled)?;
    let mut response = result.map_err(http_error)?;
    let status = response.status().as_u16();
    if status == 200 {
        return Ok(response);
    }
    let error = read_json::<AuthError>(response.body_mut(), cancelled).ok();
    check_cancelled(cancelled)?;
    let provider_code = [
        "invalid_grant",
        "invalid_refresh_token",
        "token_expired",
        "refresh_token_expired",
        "refresh_token_invalidated",
        "refresh_token_reused",
        "invalid_client",
    ]
    .into_iter()
    .find(|code| error.as_ref().is_some_and(|error| error.error == *code));
    let category = match status {
        401 => ErrorCategory::Authentication,
        403 => ErrorCategory::Permission,
        429 => ErrorCategory::Limit,
        500..=599 => ErrorCategory::Unavailable,
        _ if provider_code.is_some() => ErrorCategory::Authentication,
        _ => ErrorCategory::Rejected,
    };
    Err(AiError {
        category,
        status: Some(status),
        provider_code,
        request_id: None,
        ..category.into()
    })
}

#[derive(Deserialize)]
struct KeySet {
    keys: Vec<Jwk>,
}

#[derive(Deserialize)]
struct Jwk {
    kid: String,
    kty: String,
    alg: Option<String>,
    #[serde(rename = "use")]
    purpose: Option<String>,
    n: Option<String>,
    e: Option<String>,
}

#[derive(Deserialize)]
struct JwtHeader {
    alg: String,
    kid: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Audience {
    Single(String),
    Multiple(Vec<String>),
}

#[derive(Deserialize)]
struct Identity {
    iss: String,
    aud: Audience,
    azp: Option<String>,
    sub: String,
    email: String,
    exp: u64,
    nbf: Option<u64>,
    nonce: String,
}

fn validate_id_token(
    token: &str,
    keys: &KeySet,
    client: &str,
    nonce: &str,
    now: u64,
) -> Result<Identity, AiError> {
    let invalid = ErrorCategory::Authentication;
    let (payload, sig) = token.rsplit_once('.').ok_or(invalid)?;
    let (header, body) = payload.split_once('.').ok_or(invalid)?;
    let decode = |encoded: &str| URL_SAFE_NO_PAD.decode(encoded).map_err(|_| invalid);
    let header: JwtHeader = serde_json::from_slice(&decode(header)?).map_err(|_| invalid)?;
    if header.alg != "RS256" || header.kid.is_empty() {
        return Err(invalid.into());
    }
    let mut matches = keys.keys.iter().filter(|key| key.kid == header.kid);
    let key = matches.next().ok_or(invalid)?;
    if matches.next().is_some()
        || key.kty != "RSA"
        || key.alg.as_deref().is_some_and(|alg| alg != "RS256")
        || key
            .purpose
            .as_deref()
            .is_some_and(|purpose| purpose != "sig")
    {
        return Err(invalid.into());
    }
    let key = signature::RsaPublicKeyComponents {
        n: decode(key.n.as_deref().ok_or(invalid)?)?,
        e: decode(key.e.as_deref().ok_or(invalid)?)?,
    };
    key.verify(
        &signature::RSA_PKCS1_2048_8192_SHA256,
        payload.as_bytes(),
        &decode(sig)?,
    )
    .map_err(|_| invalid)?;
    let identity: Identity = serde_json::from_slice(&decode(body)?).map_err(|_| invalid)?;
    let audience_matches = match &identity.aud {
        Audience::Single(audience) => audience == client,
        Audience::Multiple(audiences) => {
            audiences.iter().any(|audience| audience == client)
                && (audiences.len() == 1 || identity.azp.as_deref() == Some(client))
        }
    };
    if !audience_matches
        || identity.azp.as_deref().is_some_and(|party| party != client)
        || identity.iss != ISSUER
        || identity.exp <= now
        || identity.nbf.is_some_and(|nbf| nbf > now)
        || identity.nonce != nonce
        || identity.sub.is_empty()
        || identity.email.trim().is_empty()
        || identity.email.len() > 254
        || identity.email.chars().any(char::is_control)
    {
        return Err(invalid.into());
    }
    Ok(identity)
}

#[cfg(test)]
mod tests;
