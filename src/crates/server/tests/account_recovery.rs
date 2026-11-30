use foldvia_core::{
    ServerEndpoint,
    service::{ServiceClient, ServiceError},
};
use foldvia_protocol::signaling::*;
use foldvia_server::{AppState, Store, router};
async fn service() -> (ServiceClient, tokio::task::JoinHandle<()>) {
    let state = AppState::new(
        Store::from_connection(rusqlite::Connection::open_in_memory().unwrap()).unwrap(),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint =
        ServerEndpoint::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
    let task = tokio::spawn(async move {
        axum::serve(listener, router(state)).await.unwrap();
    });
    (ServiceClient::connect(endpoint, None).await.unwrap(), task)
}
#[tokio::test]
async fn recovery_reauth_rotation_one_use_revocation_and_server_isolation() {
    let (api, server) = service().await;
    let (other, second_server) = service().await;
    let credentials = AccountLogin {
        name: "recover-user".into(),
        password: "initial-recovery-password".into(),
    };
    let account = api.login(&credentials, true).await.unwrap();
    let second = api.login(&credentials, false).await.unwrap();
    other.login(&credentials, true).await.unwrap();
    assert!(matches!(
        api.post::<_, RecoveryCode>(
            "account/recovery",
            &RecoveryRequest {
                token: account.token.clone(),
                password: "incorrect-password".into()
            }
        )
        .await,
        Err(ServiceError::Rejected(401))
    ));
    let first: RecoveryCode = api
        .post(
            "account/recovery",
            &RecoveryRequest {
                token: account.token.clone(),
                password: credentials.password.clone(),
            },
        )
        .await
        .unwrap();
    let latest: RecoveryCode = api
        .post(
            "account/recovery",
            &RecoveryRequest {
                token: account.token.clone(),
                password: credentials.password.clone(),
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        api.post_empty(
            "account/reset",
            &PasswordReset {
                name: credentials.name.clone(),
                code: first.code,
                password: "new-recovery-password".into()
            }
        )
        .await,
        Err(ServiceError::Rejected(401))
    ));
    assert!(matches!(
        other
            .post_empty(
                "account/reset",
                &PasswordReset {
                    name: credentials.name.clone(),
                    code: latest.code.clone(),
                    password: "new-recovery-password".into()
                }
            )
            .await,
        Err(ServiceError::Rejected(401))
    ));
    api.post_empty(
        "account/reset",
        &PasswordReset {
            name: credentials.name.clone(),
            code: latest.code.clone(),
            password: "new-recovery-password".into(),
        },
    )
    .await
    .unwrap();
    for token in [&account.token, &second.token] {
        assert!(matches!(
            api.devices(token).await,
            Err(ServiceError::Rejected(401))
        ));
    }
    assert!(matches!(
        api.login(&credentials, false).await,
        Err(ServiceError::Rejected(401))
    ));
    assert!(matches!(
        api.post_empty(
            "account/reset",
            &PasswordReset {
                name: credentials.name.clone(),
                code: latest.code,
                password: "another-recovery-password".into()
            }
        )
        .await,
        Err(ServiceError::Rejected(401))
    ));
    api.login(
        &AccountLogin {
            name: credentials.name.clone(),
            password: "new-recovery-password".into(),
        },
        false,
    )
    .await
    .unwrap();
    other.login(&credentials, false).await.unwrap();
    server.abort();
    second_server.abort();
}
