//! The Ryft account. During the closed beta Ryft opens only for invited
//! users: the app signs in through the Ryft website with a device code, keeps
//! a per-computer token in the keychain and asks the website every hour
//! whether the invite still holds. Offline, it keeps working for up to 7 days
//! after the last confirmation.

use std::{fmt, time::Duration};

use gpui_kit::{App, AppContext as _, SharedString, Task};
use ryft_config::{RyftAccount, SecretKey};
use serde::Deserialize;
use serde_json::json;

use crate::{ResultExt as _, workspace::AppServices};

pub const ACCOUNT_URL: &str = "https://ryft.accesshlabs.com";
const OFFLINE_GRACE_SECONDS: i64 = 7 * 24 * 60 * 60;
const CHECK_INTERVAL: Duration = Duration::from_secs(60 * 60);
const ACCESS_ENDED: &str = "Your Ryft beta access has ended.";

#[derive(Clone, Debug)]
pub struct AccountServices {
    /// The website, without a trailing slash. `RYFT_ACCOUNT_URL` overrides it.
    pub base_url: String,
}

impl AccountServices {
    pub fn new() -> Self {
        let base_url = std::env::var("RYFT_ACCOUNT_URL")
            .ok()
            .map(|url| url.trim_end_matches('/').to_string())
            .filter(|url| !url.is_empty())
            .unwrap_or_else(|| ACCOUNT_URL.to_string());
        Self { base_url }
    }
}

impl Default for AccountServices {
    fn default() -> Self {
        Self::new()
    }
}

/// Where the device token lives. Git never sees it: only hosts listed in a
/// profile's HTTPS accounts are offered to git.
pub fn token_key() -> SecretKey {
    SecretKey {
        profile_id: "ryft-account".into(),
        host: "ryft.accesshlabs.com".into(),
        username: "device".into(),
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct DeviceCode {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub verification_uri_complete: String,
    pub expires_in: u64,
    pub interval: u64,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct AccountUser {
    pub id: u64,
    pub name: String,
    pub github_username: String,
    pub avatar_url: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DevicePoll {
    Pending,
    SlowDown(u64),
    Authorized(String),
    Expired,
    Denied,
    NotInvited,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AccountError {
    /// The website no longer knows this computer's token, or there is none.
    SignedOut,
    /// The account isn't invited (anymore), with the website's message.
    NotInvited(String),
    Unreachable(String),
    Keychain(String),
}

impl fmt::Display for AccountError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SignedOut => f.write_str("You were signed out of Ryft. Sign in again."),
            Self::NotInvited(message) => f.write_str(message),
            Self::Unreachable(details) => write!(f, "Couldn't reach Ryft: {details}"),
            Self::Keychain(details) => write!(f, "Couldn't use the keychain: {details}"),
        }
    }
}

impl From<ureq::Error> for AccountError {
    fn from(error: ureq::Error) -> Self {
        Self::Unreachable(error.to_string())
    }
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(30)))
        .user_agent(concat!("Ryft/", env!("CARGO_PKG_VERSION")))
        .build()
        .new_agent()
}

fn unexpected_status(status: u16) -> AccountError {
    AccountError::Unreachable(format!("HTTP {status}"))
}

/// Starts a sign-in: the user approves the returned code on the website.
pub fn request_device_code(base: &str) -> Result<DeviceCode, AccountError> {
    let mut response = agent()
        .post(format!("{base}/api/app/device/code"))
        .header("Accept", "application/json")
        .send_json(json!({ "name": device_name(), "platform": platform() }))?;
    match response.status().as_u16() {
        200 => Ok(response.body_mut().read_json()?),
        status => Err(unexpected_status(status)),
    }
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: Option<String>,
    error: Option<String>,
    interval: Option<u64>,
}

/// Asks whether the user approved the code yet.
pub fn poll_device_code(base: &str, device_code: &str) -> Result<DevicePoll, AccountError> {
    let mut response = agent()
        .post(format!("{base}/api/app/device/token"))
        .header("Accept", "application/json")
        .send_json(json!({ "device_code": device_code }))?;
    let status = response.status().as_u16();
    if status != 200 && status != 400 {
        return Err(unexpected_status(status));
    }
    let body: TokenResponse = response.body_mut().read_json()?;
    if let Some(token) = body.access_token {
        return Ok(DevicePoll::Authorized(token));
    }
    match body.error.as_deref() {
        Some("authorization_pending") => Ok(DevicePoll::Pending),
        Some("slow_down") => Ok(DevicePoll::SlowDown(body.interval.unwrap_or(5))),
        Some("expired_token") => Ok(DevicePoll::Expired),
        Some("access_denied") => Ok(DevicePoll::Denied),
        Some("not_invited") => Ok(DevicePoll::NotInvited),
        _ => Err(AccountError::Unreachable("unexpected response".into())),
    }
}

#[derive(Deserialize)]
struct MessageBody {
    message: Option<String>,
}

/// The signed-in account, while its invite holds.
pub fn fetch_account(base: &str, token: &str) -> Result<AccountUser, AccountError> {
    let mut response = agent()
        .get(format!("{base}/api/app/account"))
        .header("Accept", "application/json")
        .header("Authorization", format!("Bearer {token}"))
        .call()?;
    match response.status().as_u16() {
        200 => Ok(response.body_mut().read_json()?),
        401 => Err(AccountError::SignedOut),
        403 => {
            let message = response
                .body_mut()
                .read_json::<MessageBody>()
                .ok()
                .and_then(|body| body.message)
                .unwrap_or_else(|| ACCESS_ENDED.to_string());
            Err(AccountError::NotInvited(message))
        }
        status => Err(unexpected_status(status)),
    }
}

/// Forgets this computer's token on the website.
pub fn sign_out_device(base: &str, token: &str) -> Result<(), AccountError> {
    let response = agent()
        .delete(format!("{base}/api/app/device"))
        .header("Accept", "application/json")
        .header("Authorization", format!("Bearer {token}"))
        .call()?;
    match response.status().as_u16() {
        204 | 401 => Ok(()),
        status => Err(unexpected_status(status)),
    }
}

/// The name the website lists this computer under.
fn device_name() -> String {
    let name = if cfg!(target_os = "macos") {
        std::process::Command::new("/usr/sbin/scutil")
            .args(["--get", "ComputerName"])
            .output()
            .ok()
            .filter(|output| output.status.success())
            .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
    } else if cfg!(windows) {
        std::env::var("COMPUTERNAME").ok()
    } else {
        std::fs::read_to_string("/etc/hostname").ok()
    };
    let name = name.as_deref().map(str::trim).unwrap_or_default();
    if name.is_empty() {
        "This computer".to_string()
    } else {
        name.chars().take(100).collect()
    }
}

fn platform() -> Option<&'static str> {
    match std::env::consts::OS {
        "macos" => Some("macos"),
        "windows" => Some("windows"),
        "linux" => Some("linux"),
        _ => None,
    }
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// Why the workspace is locked behind the sign-in screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GateReason {
    /// No account on this computer yet.
    SignIn,
    /// The website signed this computer out or ended the invite.
    Revoked(SharedString),
    /// The website hasn't confirmed the invite for longer than the offline grace.
    Reconnect,
}

/// `None` while Ryft may be used.
pub fn gate_reason(cx: &App) -> Option<GateReason> {
    let Some(account) = &AppServices::global(cx).state.ryft_account else {
        return Some(GateReason::SignIn);
    };
    (now() - account.verified_at > OFFLINE_GRACE_SECONDS).then_some(GateReason::Reconnect)
}

pub fn is_locked(cx: &App) -> bool {
    gate_reason(cx).is_some()
}

fn keychain_error(error: impl fmt::Display) -> AccountError {
    AccountError::Keychain(error.to_string())
}

fn remember(user: AccountUser, cx: &mut App) {
    AppServices::update_state(cx, |state| {
        state.ryft_account = Some(RyftAccount {
            id: user.id,
            name: user.name,
            login: user.github_username,
            avatar_url: user.avatar_url,
            verified_at: now(),
        });
    });
}

/// Confirms the new device token with the website, then keeps it.
pub fn finish_sign_in(token: String, cx: &mut App) -> Task<Result<(), AccountError>> {
    let services = AppServices::global(cx);
    let base = services.account.base_url.clone();
    let secrets = services.secrets.clone();
    let task = cx.background_spawn(async move {
        let user = fetch_account(&base, &token)?;
        secrets.set(&token_key(), &token).map_err(keychain_error)?;
        Ok::<_, AccountError>(user)
    });
    cx.spawn(async move |cx| {
        let user = task.await?;
        cx.update(|cx| remember(user, cx));
        Ok(())
    })
}

/// Asks the website whether the invite still holds. A revoked token or invite
/// signs this computer out; an unreachable website changes nothing.
pub fn verify(cx: &mut App) -> Task<Result<(), AccountError>> {
    let services = AppServices::global(cx);
    let base = services.account.base_url.clone();
    let secrets = services.secrets.clone();
    let task = cx.background_spawn(async move {
        let token = secrets
            .get(&token_key())
            .map_err(keychain_error)?
            .ok_or(AccountError::SignedOut)?;
        fetch_account(&base, &token)
    });
    cx.spawn(async move |cx| {
        let result = task.await;
        cx.update(|cx| match &result {
            Ok(user) => remember(user.clone(), cx),
            Err(AccountError::SignedOut | AccountError::NotInvited(_)) => forget(cx),
            Err(_) => {}
        });
        result.map(|_| ())
    })
}

/// Drops the account and its token on this computer only.
pub fn forget(cx: &mut App) {
    AppServices::update_state(cx, |state| state.ryft_account = None);
    let secrets = AppServices::global(cx).secrets.clone();
    cx.background_spawn(async move {
        secrets.delete(&token_key()).log_err();
    })
    .detach();
}

/// Signs this computer out on the website too, and locks Ryft.
pub fn sign_out(cx: &mut App) {
    let services = AppServices::global(cx);
    let base = services.account.base_url.clone();
    let secrets = services.secrets.clone();
    cx.background_spawn(async move {
        let token = secrets.get(&token_key()).log_err().flatten();
        secrets.delete(&token_key()).log_err();
        if let Some(token) = token {
            sign_out_device(&base, &token).log_err();
        }
    })
    .detach();
    AppServices::update_state(cx, |state| state.ryft_account = None);
    crate::workspace::show_sign_in(GateReason::SignIn, cx);
}

/// Verifies the account and locks the workspace when access ended, or when
/// the website has been unreachable for longer than the offline grace.
pub fn check(cx: &mut App) -> Task<()> {
    if AppServices::global(cx).state.ryft_account.is_none() {
        return Task::ready(());
    }
    let verify = verify(cx);
    cx.spawn(async move |cx| {
        let result = verify.await;
        cx.update(|cx| match result {
            Ok(()) => {}
            Err(AccountError::SignedOut) => crate::workspace::show_sign_in(
                GateReason::Revoked(AccountError::SignedOut.to_string().into()),
                cx,
            ),
            Err(AccountError::NotInvited(message)) => {
                crate::workspace::show_sign_in(GateReason::Revoked(message.into()), cx)
            }
            Err(_) => {
                if gate_reason(cx) == Some(GateReason::Reconnect) {
                    crate::workspace::show_sign_in(GateReason::Reconnect, cx);
                }
            }
        });
    })
}

/// Checks the account at launch and every hour after.
pub fn init(cx: &mut App) {
    cx.spawn(async move |cx| {
        loop {
            cx.update(check).await;
            cx.background_executor().timer(CHECK_INTERVAL).await;
        }
    })
    .detach();
}
