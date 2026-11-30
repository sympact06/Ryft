use ryft_github::test_support::{MockServer, reply};
use serde_json::json;

use super::*;

const HOST: &str = "urn:uuid:591a10d6-8369-4a68-b081-c54bdf1554ad";
const ID_TOKEN: &str = "eyJhbGciOiJSUzI1NiIsImtpZCI6InRlc3Qta2V5In0.eyJpc3MiOiJodHRwczovL2F1dGgub3BlbmFpLmNvbSIsImF1ZCI6Im9haWFwcF9leHBlY3RlZCIsInN1YiI6Im9wYXF1ZSIsImVtYWlsIjoidGVzdEBleGFtcGxlLmludmFsaWQiLCJleHAiOjUwMCwibm9uY2UiOiJ0ZXN0LW5vbmNlIn0.Dqn55BeFb2bN1EPfacxXSiQavMycwltT5Ib04oGwz9glAEgTgIpKtdwCHmU7666OrFPUQBZOWv--Wo64kjuLxs5sEqhvpuhMLn--kLjHfEpOocOAAAOjdpO6WJzhDaWrTvq0uV3jTn9N2uVYrBe7lXLryTgbjEFCpE5w3mv4yv2dzOsZGLCZ9oLkVsY9rmCrpQ8pT43K9qAdTMCckD7GxkxGjVH_Hc0EWjFZvStVMgm1DXQ6_D4hiEJk47-0FamLGHXaynIWPIUNH53TELEHMKkWmS5deGzVcxldPF5AqZIiPuTKduj9zwDU2O7RnDYcGgIhDkkJwpDzNOo0hnmxDA";
const DIFFERENT_ISSUER: &str = "eyJhbGciOiJSUzI1NiIsImtpZCI6InRlc3Qta2V5In0.eyJpc3MiOiJodHRwczovL290aGVyLmludmFsaWQiLCJhdWQiOiJvYWlhcHBfZXhwZWN0ZWQiLCJzdWIiOiJvcGFxdWUiLCJlbWFpbCI6InRlc3RAZXhhbXBsZS5pbnZhbGlkIiwiZXhwIjo1MDAsIm5vbmNlIjoidGVzdC1ub25jZSJ9.nwKQtlArvXgiV3ExPHqsAKb9mxqfn9lAwdM6jdR6E5tFla5ue4rfJBnvR0RVWIr4IdFmk4o-Y5PEe_ftDC6hghqBMQaeJRgOnW2W4eLV60zR71deqIgBw6jzIIQ_S0Ipsp2Mgoe4XtLYUyF67271odbCJLYQns4CVg4yO6cMJrzVfJR_4ISZGmS0GCA81JfGPkdM8NareknmIgUyEv30J2iyCkNhLzCUTXsC-RAuNhZHRPcIJueU61z7Mf_DfXr6nlyXCdlWtfBrmfENU3H6NDjTy95dxXfN8vSC_Qo6YJplagjHD_mf3ZKj6IR5uqa1b29HfNYhyu_PoivJvZcXbg";

fn keys() -> KeySet {
    let hex = "AB67272EB576DCDA82297EDF99EAC37CB799E44A489874713F102A713408B7FE0CD9B8B8C14CE03680BB1C13BA69D475F77DD770796F57981DBA2727156AA8F6F106BE1C2C1656939CB5E1B3644925E48373DF1A5FE9CC2ABB4DA2C923D800066514D7F049F170CBA6F8C5CCFEE0ECB7476A7F3B4C0C58BD4FACAAFE31F9C0117CE1EDE41B2F246D551B839754251B8C922B7B6DE48276CF5BD7F1804296848AA6C7CA24CA80035051936FE1B0300B74006B49BDD839D1F0720EE96BCCB142BFD6AAE7E3859804D4D4CA472D6747A8989BAF832BEF63211FD0774E6C7512091E5B5EBDB5F5501ABC4EC4B163B16B9ADE44950DCFFCA4422AEB6711F0773FDD27";
    let modulus: Vec<u8> = (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
        .collect();
    KeySet {
        keys: vec![Jwk {
            kid: "test-key".into(),
            kty: "RSA".into(),
            alg: Some("RS256".into()),
            purpose: Some("sig".into()),
            n: Some(URL_SAFE_NO_PAD.encode(modulus)),
            e: Some("AQAB".into()),
        }],
    }
}

fn account(client_id: &str, scope: &str) -> Account {
    let tokens = TokenReply {
        id_token: Some("old-id".into()),
        access_token: "old-access".into(),
        refresh_token: Some("old-refresh".into()),
        token_type: "Bearer".into(),
        expires_in: 5,
        scope: Some(scope.into()),
        earliest_refresh_at: None,
    }
    .into_tokens(None)
    .unwrap();
    Account {
        email: "same@example.invalid".into(),
        issuer: ISSUER.into(),
        subject: "opaque".into(),
        client_id: client_id.into(),
        ext_agent_host_id: HOST.into(),
        tokens: Some(tokens),
    }
}

#[test]
fn jwt_checks_signature_issuer_audience_nonce_and_expiration() {
    let keys = keys();
    let verified =
        validate_id_token(ID_TOKEN, &keys, "oaiapp_expected", "test-nonce", 499).unwrap();
    assert_eq!(verified.sub, "opaque");
    for (token, client, nonce, now) in [
        (DIFFERENT_ISSUER, "oaiapp_expected", "test-nonce", 499),
        (ID_TOKEN, "oaiapp_different", "test-nonce", 499),
        (ID_TOKEN, "oaiapp_expected", "different", 499),
        (ID_TOKEN, "oaiapp_expected", "test-nonce", 500),
        (
            ID_TOKEN.strip_suffix("DA").unwrap(),
            "oaiapp_expected",
            "test-nonce",
            499,
        ),
    ] {
        assert!(validate_id_token(token, &keys, client, nonce, now).is_err());
    }
}

#[test]
fn callback_rejects_wrong_state_and_never_uses_another_workspace_client() {
    let first = account("oaiapp_one", SCOPES);
    let second = account("oaiapp_two", SCOPES);
    assert_eq!(first.email, second.email);
    let login = SignIn::start(HOST, Some(first), true).unwrap();
    let raw = |method, path, args: &str, host: &str| {
        format!("{method} {path}?{args} HTTP/1.1\r\nHost: {host}")
    };
    for request in [
        raw("GET", PATH, "state=wrong&code=code", &login.address),
        raw(
            "POST",
            PATH,
            &format!("state={}&code=code", login.state),
            &login.address,
        ),
        raw(
            "GET",
            "/callback",
            &format!("state={}&code=code", login.state),
            &login.address,
        ),
        raw(
            "GET",
            PATH,
            &format!("state={}&code=code", login.state),
            "localhost:9",
        ),
        raw(
            "GET",
            PATH,
            &format!("state={}&state=wrong&code=code", login.state),
            &login.address,
        ),
    ] {
        assert!(login.parse_callback(&request).is_none());
    }
    let request = raw(
        "GET",
        PATH,
        &format!(
            "state={}&code=code&client_id={}",
            login.state, second.client_id
        ),
        &login.address,
    );
    assert!(login.parse_callback(&request).unwrap().is_err());
    let request = raw(
        "GET",
        PATH,
        &format!("state={}&code=code", login.state),
        &login.address,
    );
    assert_eq!(
        login.parse_callback(&request).unwrap().unwrap().client_id,
        "oaiapp_one"
    );
    let query: std::collections::HashMap<_, _> = login.authorization.query_pairs().collect();
    assert_eq!(query["prompt"], "consent");
    assert_eq!(query["scope"], SCOPES);
    assert_eq!(query["client_id"], "oaiapp_one");
    assert!(!query.contains_key("agent_name_hint"));
}

#[test]
fn identity_only_reply_stays_connected_without_inference() {
    let mut account = account("oaiapp_example", "openid profile email");
    assert!(account.signed_in());
    assert!(!account.permits_inference());
    assert!(account.access_token().is_err());
    account.clear_session();
    let value = serde_json::to_value(&account).unwrap();
    assert!(value.get("access_token").is_none());
    assert!(value.get("refresh_token").is_none());
    assert!(value.get("id_token").is_none());
    let reloaded: Account = serde_json::from_value(value).unwrap();
    assert_eq!(reloaded.client_id, "oaiapp_example");
    assert!(!reloaded.signed_in());
}

#[test]
fn refresh_rotates_together_and_clears_only_terminal_errors() {
    let cancelled = AtomicBool::new(false);
    let server = MockServer::start(|request, _| {
        if request.body.contains("refresh_token=old-refresh") {
            reply(
                200,
                &json!({ "access_token": "new-access", "refresh_token": "new-refresh",
                "token_type": "Bearer", "expires_in": 3600 })
                .to_string(),
            )
        } else {
            reply(400, r#"{"error":"invalid_grant"}"#)
        }
    })
    .unwrap();
    let transport = client(&server);
    let mut account = account("oaiapp_expected", SCOPES);
    assert!(refresh_if_needed(&transport, &mut account, &cancelled).unwrap());
    let tokens = account.tokens.as_mut().unwrap();
    assert_eq!(tokens.access_token, "new-access");
    assert_eq!(tokens.refresh_token.as_deref(), Some("new-refresh"));
    assert_eq!(tokens.id_token.as_deref(), Some("old-id"));
    tokens.expires_in = 1;
    let unavailable = MockServer::start(|_, _| reply(503, "{}")).unwrap();
    assert!(refresh_if_needed(&client(&unavailable), &mut account, &cancelled).is_err());
    assert!(account.signed_in());
    assert!(refresh_if_needed(&transport, &mut account, &cancelled).is_err());
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().all(|request| {
        request.method == "POST"
            && request.path == TOKEN
            && request
                .body
                .contains("resource=https%3A%2F%2Fapi.openai.com%2Fv1")
    }));
    assert!(!account.signed_in());
}

#[test]
fn revocation_retries_once_on_temporary_failure() {
    let server = MockServer::start(|_, _| reply(503, "{}")).unwrap();
    let account = account("oaiapp_expected", SCOPES);
    assert!(revoke(&client(&server), &account).is_err());
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().all(|request| request.path == REVOKE
        && request.body.contains("client_id=oaiapp_expected")
        && request.body.contains("token=old-refresh")));
}

fn client(server: &MockServer) -> Client {
    Client::for_loopback(server.base().trim_start_matches("http://").parse().unwrap())
}
