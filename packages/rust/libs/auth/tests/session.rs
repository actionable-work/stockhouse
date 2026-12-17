//! Logout, status and secrecy of sign-in errors.

mod common;
use common::*;
use std::sync::Arc;
use std::time::Duration;
use stockhouse_auth::{Failure, LogoutOutcome, Transient, logout, status};
use stockhouse_credentials::{CredentialError, CredentialSource};
use stockhouse_oauth_fake::Scripted;
use stockhouse_token_store::FILE_NAME;

#[cfg_attr(any(), bloomery("CLIENT-CREDS-SESSION-001"))]
#[test]
fn logout_revokes_the_refresh_token_then_deletes() {
    let s = Setup::new();
    let (_, refresh) = s.sign_in(NOW, NOW + 600);
    assert_eq!(logout(&s.config), Ok(LogoutOutcome::Revoked));
    let revocations = s.fake.state().seen("/oauth/revoke");
    assert_eq!(revocations.len(), 1);
    assert_eq!(revocations[0].field("token"), Some(refresh.as_str()));
    assert_eq!(
        revocations[0].field("token_type_hint"),
        Some("refresh_token")
    );
    assert_eq!(revocations[0].field("client_id"), Some("stockhouse-test"));
    assert!(s.stored().is_none());
    assert!(s.fake.state().access.is_none(), "family ended");
    s.store("no-refresh-access", None, NOW, NOW + 600);
    assert_eq!(logout(&s.config), Ok(LogoutOutcome::NothingRevoked));
    assert_eq!(s.fake.state().seen("/oauth/revoke").len(), 1);
    assert!(s.stored().is_none());
}

#[cfg_attr(any(), bloomery("CLIENT-CREDS-SESSION-002"))]
#[test]
fn logout_deletes_even_when_revocation_fails() {
    let s = Setup::new();
    let cases = [
        (
            Scripted::json(503, ""),
            Failure::Transient(Transient::Status(503)),
        ),
        (
            Scripted {
                location: Some(s.fake.url("x")),
                ..Scripted::json(302, "")
            },
            Failure::Transient(Transient::Redirect(302)),
        ),
        (
            Scripted {
                delay: Duration::from_secs(4),
                ..Scripted::json(200, "")
            },
            Failure::Transient(Transient::Transport),
        ),
    ];
    for (reply, failure) in cases {
        s.sign_in(NOW, NOW + 600);
        let before = s.fake.state().seen("/oauth/revoke").len();
        s.fake.state().script("/oauth/revoke", reply);
        assert_eq!(
            logout(&s.config),
            Ok(LogoutOutcome::RevocationFailed(failure))
        );
        assert!(s.stored().is_none());
        assert_eq!(s.fake.state().seen("/oauth/revoke").len(), before + 1);
    }
}

#[cfg_attr(any(), bloomery("CLIENT-CREDS-SESSION-003"))]
#[test]
fn logout_without_tokens_contacts_nothing() {
    let s = Setup::new();
    assert_eq!(logout(&s.config), Ok(LogoutOutcome::NotSignedIn));
    assert!(s.fake.state().requests.is_empty());
}

#[cfg_attr(any(), bloomery("CLIENT-CREDS-SESSION-004"))]
#[test]
fn logout_cannot_be_undone_by_a_concurrent_refresh() {
    let s = Arc::new(Setup::new());
    s.sign_in(NOW, NOW + 30);
    s.fake.state().script(
        "/oauth/revoke",
        Scripted {
            delay: Duration::from_millis(500),
            ..Scripted::json(200, "")
        },
    );
    let other = s.clone();
    let logout_thread = std::thread::spawn(move || logout(&other.config));
    std::thread::sleep(Duration::from_millis(200));
    let result = s.credential().credential().map(|_| ());
    assert_eq!(logout_thread.join().unwrap(), Ok(LogoutOutcome::Revoked));
    assert_eq!(result, Err(CredentialError::SignedOut));
    assert_eq!(s.token_requests(), 0);
}

#[cfg_attr(any(), bloomery("CLIENT-CREDS-SESSION-005"))]
#[test]
fn status_reports_the_session_without_tokens() {
    let s = Setup::new();
    let json = |s: &Setup| serde_json::to_string(&status(&s.config, s.clock.as_ref())).unwrap();
    assert_eq!(
        json(&s),
        r#"{"credential_mode":"interactive","signed_in":false,"store":"file"}"#
    );
    let (access, refresh) = s.sign_in(NOW, NOW + 600);
    s.clock.set(NOW + 88);
    let text = json(&s);
    assert_eq!(
        text,
        format!(
            r#"{{"credential_mode":"interactive","signed_in":true,"expires_at":{},"expires_in_secs":512,"refreshable":true,"store":"file"}}"#,
            NOW + 600
        )
    );
    assert!(!text.contains(&access) && !text.contains(&refresh));
    s.clock.set(NOW + 700);
    assert!(
        status(&s.config, s.clock.as_ref()).signed_in,
        "expired but refreshable"
    );
    s.store("expired", None, NOW, NOW + 600);
    assert!(!status(&s.config, s.clock.as_ref()).signed_in);
    std::fs::write(s.root.join("store").join(FILE_NAME), b"garbage").unwrap();
    assert_eq!(
        json(&s),
        r#"{"credential_mode":"interactive","signed_in":false,"store":"file","error":"corrupt"}"#
    );
}

#[cfg_attr(any(), bloomery("CLIENT-CREDS-SESSION-006"))]
#[test]
fn logout_discards_an_untrusted_store_without_revoking() {
    let s = Setup::new();
    s.sign_in(NOW, NOW + 600);
    std::fs::write(s.root.join("store").join(FILE_NAME), b"garbage").unwrap();
    assert_eq!(logout(&s.config), Ok(LogoutOutcome::NothingRevoked));
    s.sign_in(NOW, NOW + 600);
    let other = s.fake.config(&format!(
        "mode = \"file\"\ndirectory = \"{}\"",
        s.root.join("store").display()
    ));
    let other =
        stockhouse_auth::AuthConfig::parse(&other.replace("stockhouse-test", "another-client"))
            .unwrap();
    assert_eq!(logout(&other), Ok(LogoutOutcome::NothingRevoked));
    assert!(s.fake.state().seen("/oauth/revoke").is_empty());
    assert!(!s.root.join("store").join(FILE_NAME).exists());
}

#[cfg_attr(any(), bloomery("CLIENT-CREDS-SECRET-004"))]
#[test]
fn sign_in_errors_never_contain_secrets() {
    let s = Setup::new();
    s.sign_in(NOW, NOW + 30);
    s.clock.set(NOW + 31);
    let mut texts = Vec::new();
    for reply in [
        Scripted::error(400, "invalid_client"),
        Scripted::json(503, "{\"error\":\"canary-description-body\"}"),
        Scripted::error(400, "invalid_grant"),
    ] {
        s.fake.state().script("/oauth/token", reply);
        let error = s.credential().credential().unwrap_err();
        texts.push(format!("{error} {error:?}"));
    }
    s.sign_in(NOW, NOW + 600);
    s.fake
        .state()
        .script("/oauth/revoke", Scripted::error(400, "invalid_request"));
    let outcome = logout(&s.config).unwrap();
    texts.push(format!("{outcome:?}"));
    if let LogoutOutcome::RevocationFailed(failure) = outcome {
        texts.push(failure.to_string());
    }
    texts.push(format!("{:?}", s.config));
    for text in texts {
        s.assert_no_secret(&text);
    }
}

mod machine {
    //! Synthetic machine secrets and token responses.

    use super::common::{NOW, Setup, expose};
    use std::{fs, os::unix::fs::PermissionsExt, sync::Arc};
    use stockhouse_auth::{
        AuthConfig, AuthConfigError, LogoutOutcome, ServerCredential, SystemClock, logout, status,
    };
    use stockhouse_credentials::{CredentialError, CredentialSource};
    use stockhouse_oauth_fake::Scripted;

    const TOKEN: &str = "/oauth/token";
    const SECRET: &str = "synthetic+&=%";
    const OK: &str =
        r#"{"access_token":"synthetic-access","token_type":"Bearer","expires_in":3600}"#;

    fn machine() -> Setup {
        let mut s = Setup::new();
        let path = s.root.join("secret");
        fs::write(&path, format!("{SECRET}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let file = s.root.join("auth.toml");
        let text = fs::read_to_string(&file).unwrap();
        let text = text
            .lines()
            .filter(|line| !line.starts_with("scopes"))
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&file, format!("client_secret_file = {path:?}\n{text}")).unwrap();
        s.config = Arc::new(AuthConfig::load(&file).unwrap());
        s
    }

    #[cfg_attr(any(), bloomery("CLIENT-CREDS-MACHINE-002"))]
    #[cfg_attr(any(), bloomery("CLIENT-CREDS-MACHINE-012"))]
    #[test]
    fn safe_paths_and_distinct_bindings() {
        let s = Setup::new();
        let text = fs::read_to_string(s.root.join("auth.toml")).unwrap();
        let parse =
            |path: &str| AuthConfig::parse(&format!("client_secret_file = {path:?}\n{text}"));
        for path in ["secret", "/nix/store/file", "/run/../file", "/run/./secret"] {
            assert_eq!(parse(path), Err(AuthConfigError::InvalidClientSecretFile));
        }
        let mut config = parse("/run/key").unwrap();
        let binding = config.binding();
        assert_ne!(binding, s.config.binding());
        assert_ne!(binding, parse("/run/other").unwrap().binding());
        config.scopes.pop();
        assert_ne!(binding, config.binding());
    }

    #[cfg_attr(any(), bloomery("CLIENT-CREDS-MACHINE-001"))]
    #[cfg_attr(any(), bloomery("CLIENT-CREDS-MACHINE-003"))]
    #[cfg_attr(any(), bloomery("CLIENT-CREDS-MACHINE-005"))]
    #[cfg_attr(any(), bloomery("CLIENT-CREDS-MACHINE-006"))]
    #[cfg_attr(any(), bloomery("CLIENT-CREDS-MACHINE-007"))]
    #[test]
    fn shared_token_and_rotated_secret() {
        let s = machine();
        s.fake.state().script(TOKEN, Scripted::json(200, OK));
        let workers: Vec<_> = (0..4)
            .map(|_| {
                let c = s.credential();
                std::thread::spawn(move || expose(&c.credential().unwrap()))
            })
            .collect();
        for worker in workers {
            assert_eq!(worker.join().unwrap(), "synthetic-access");
        }
        let set = s.stored().unwrap();
        assert_eq!(set.expires_at, NOW + 3600);
        assert!(set.refresh_token.is_none());
        let first = s.fake.state().seen(TOKEN).remove(0);
        assert_eq!(first.method, "POST");
        assert_eq!(first.authorization, None);
        assert_eq!(
            first.fields,
            vec![
                ("grant_type".into(), "client_credentials".into()),
                ("client_secret".into(), SECRET.into()),
                ("scope".into(), "cache:read cache:write".into()),
            ]
        );
        fs::write(s.root.join("secret"), "synthetic-rotated").unwrap();
        s.clock.set(NOW + 3539);
        s.credential().credential().unwrap();
        assert_eq!(s.token_requests(), 1);
        s.clock.set(NOW + 3540);
        s.fake.state().script(
        TOKEN,
        Scripted::json(200, r#"{"access_token":"renewed","token_type":"Bearer","expires_in":3600,"refresh_token":"unexpected"}"#),
    );
        assert_eq!(expose(&s.credential().credential().unwrap()), "renewed");
        assert!(s.stored().unwrap().refresh_token.is_none());
        let requests = s.fake.state().seen(TOKEN);
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[1].field("client_secret"),
            Some("synthetic-rotated")
        );
        assert_eq!(requests[1].field("grant_type"), Some("client_credentials"));
    }

    #[cfg_attr(any(), bloomery("CLIENT-CREDS-MACHINE-004"))]
    #[test]
    fn refuse_unsafe_or_malformed_secret_locally() {
        let s = machine();
        let path = s.root.join("secret");
        fs::write(&path, "synthetic\n\n").unwrap();
        assert_eq!(
            s.credential().credential().unwrap_err(),
            CredentialError::Malformed
        );
        for mode in [0o640, 0o604] {
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            assert_eq!(
                s.credential().credential().unwrap_err(),
                CredentialError::PermissionsTooOpen { mode }
            );
        }
        assert_eq!(s.token_requests(), 0);
    }

    #[test]
    #[ignore]
    fn rejection_child() {
        let file = std::env::var("MACHINE_CONFIG").unwrap();
        let config = AuthConfig::load(file.as_ref()).unwrap();
        let c = ServerCredential::new(Arc::new(config), Arc::new(SystemClock));
        let error = c.credential().unwrap_err();
        assert_eq!(error, CredentialError::RefreshRejected);
        assert!(!format!("{error:?} {error}").contains(SECRET));
    }

    #[cfg_attr(any(), bloomery("CLIENT-CREDS-MACHINE-008"))]
    #[test]
    fn rejection_logs_classification_only() {
        let s = machine();
        for code in ["invalid_client", "invalid_scope"] {
            let body = format!(r#"{{"error":"{code}","error_description":"{SECRET}"}}"#);
            s.fake.state().script(TOKEN, Scripted::json(401, &body));
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "machine::rejection_child",
                    "--ignored",
                    "--nocapture",
                ])
                .env("MACHINE_CONFIG", s.root.join("auth.toml"))
                .output()
                .unwrap();
            assert!(output.status.success());
            assert_eq!(
                output.stderr,
                format!("ERROR stockhouse-auth: client_credentials: server answered {code}\n")
                    .as_bytes()
            );
            assert!(!String::from_utf8(output.stdout).unwrap().contains(SECRET));
        }
    }

    #[cfg_attr(any(), bloomery("CLIENT-CREDS-MACHINE-009"))]
    #[test]
    fn rate_limit_and_transient_fallback() {
        let s = machine();
        let c = s.credential();
        let mut reply = Scripted::error(429, "slow_down");
        reply.retry_after = Some(30);
        s.fake.state().script(TOKEN, reply);
        for offset in [0, 29] {
            s.clock.set(NOW + offset);
            assert_eq!(
                c.credential().unwrap_err(),
                CredentialError::RefreshUnavailable
            );
        }
        assert_eq!(s.token_requests(), 1);
        s.clock.set(NOW + 30);
        s.store("old", None, NOW, NOW + 35);
        s.fake.state().script(TOKEN, Scripted::json(503, ""));
        assert_eq!(expose(&c.credential().unwrap()), "old");
        s.clock.set(NOW + 35);
        assert_eq!(
            c.credential().unwrap_err(),
            CredentialError::RefreshUnavailable
        );
        assert_eq!(s.token_requests(), 2);
    }

    #[cfg_attr(any(), bloomery("CLIENT-CREDS-MACHINE-010"))]
    #[cfg_attr(any(), bloomery("CLIENT-CREDS-MACHINE-011"))]
    #[test]
    fn offline_status_and_local_logout() {
        let mut s = Setup::new();
        assert_eq!(
            status(&s.config, s.clock.as_ref()).credential_mode,
            "interactive"
        );
        Arc::make_mut(&mut s.config).client_secret_file = Some(s.root.join("absent"));
        s.store("synthetic", None, NOW, NOW + 3600);
        let report = status(&s.config, s.clock.as_ref());
        assert_eq!(report.credential_mode, "client_credentials");
        assert_eq!(report.refreshable, Some(false));
        assert_eq!(logout(&s.config), Ok(LogoutOutcome::NothingRevoked));
        assert!(s.stored().is_none());
        assert!(s.fake.state().requests.is_empty());
    }

    #[cfg_attr(any(), bloomery("CLIENT-CREDS-MACHINE-018"))]
    #[test]
    fn guarded_invalidation_uses_custom_scope() {
        let mut s = machine();
        Arc::make_mut(&mut s.config).scopes.truncate(1);
        s.store("old", None, NOW, NOW + 3600);
        let c = s.credential();
        let old = c.credential().unwrap();
        assert!(!c.invalidate(&old));
        s.clock.set(NOW + 60);
        assert!(c.invalidate(&old));
        s.fake.state().script(TOKEN, Scripted::json(200, OK));
        assert_eq!(expose(&c.credential().unwrap()), "synthetic-access");
        assert_eq!(
            s.fake.state().seen(TOKEN)[0].field("scope"),
            Some("cache:read")
        );
    }
}
