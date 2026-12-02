use ed25519_dalek::SigningKey;
use foldvia_core::{
    ServerEndpoint,
    service::{ServiceClient, ServiceError},
};
use foldvia_protocol::{DeviceId, Permissions, signaling::*};
use foldvia_server::{AppState, Store, router};
use foldvia_transport::DeviceIdentity;
use std::time::{SystemTime, UNIX_EPOCH};
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}
fn device(name: &str, server: foldvia_protocol::ServerId) -> (SigningKey, DeviceDescriptor) {
    let key = SigningKey::generate(&mut rand::rngs::OsRng);
    let noise = DeviceIdentity::generate().unwrap();
    let d = DeviceDescriptor {
        server: Some(server),
        identity: DeviceId::of_key(&key.verifying_key()),
        noise: noise.public,
        signing_key: key.verifying_key().to_bytes(),
        name: name.into(),
        certificate: rand::random(),
        direct: vec![],
        signature: Vec::new(),
    }
    .sign(&key)
    .unwrap();
    (key, d)
}
#[tokio::test]
async fn bound_device_pages_are_complete_ordered_and_scoped() {
    let state = AppState::new(
        Store::from_connection(rusqlite::Connection::open_in_memory().unwrap()).unwrap(),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, router(state)).await.unwrap();
    });
    let api = ServiceClient::connect(ServerEndpoint::parse(&url).unwrap(), None)
        .await
        .unwrap();
    let login = AccountLogin {
        name: "pagination".into(),
        password: "real-pagination-password".into(),
    };
    let mut expected = Vec::new();
    let mut last_token = String::new();
    for i in 0..35 {
        let account = api.login(&login, i == 0).await.unwrap();
        let (key, d) = device(&format!("Device {i:02}"), api.server());
        let registration = api.register(&d, &key).await.unwrap();
        api.bind(&registration.lease, &d, &key, &account.token)
            .await
            .unwrap();
        expected.push(d.identity);
        last_token = account.token;
    }
    let devices = api.devices(&last_token).await.unwrap();
    assert_eq!(devices.len(), 35);
    let mut actual: Vec<_> = devices.iter().map(|d| d.device).collect();
    actual.sort_by_key(|d| d.0);
    expected.sort_by_key(|d| d.0);
    assert_eq!(actual, expected);
    assert!(devices.windows(2).all(|w| w[0].name < w[1].name));
    let other = api
        .login(
            &AccountLogin {
                name: "other-owner".into(),
                password: "different-owner-secret".into(),
            },
            true,
        )
        .await
        .unwrap();
    assert!(api.devices(&other.token).await.unwrap().is_empty());
    for _ in 0..10 {
        assert!(matches!(
            api.login(
                &AccountLogin {
                    name: "other-owner".into(),
                    password: "incorrect-password".into()
                },
                false
            )
            .await,
            Err(ServiceError::Rejected(401))
        ));
    }
    assert!(matches!(
        api.login(
            &AccountLogin {
                name: "other-owner".into(),
                password: "incorrect-password".into()
            },
            false
        )
        .await,
        Err(ServiceError::Rejected(429))
    ));
    assert!(
        api.post::<_, DevicePage>(
            "account/devices",
            &DevicePageRequest {
                token: last_token,
                after: None,
                limit: 0
            }
        )
        .await
        .is_err()
    );
    server.abort();
}
#[tokio::test]
async fn real_device_binding_consent_replay_revocation_and_epochs() {
    let state = AppState::new(
        Store::from_connection(rusqlite::Connection::open_in_memory().unwrap()).unwrap(),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, router(state)).await.unwrap();
    });
    let api = ServiceClient::connect(ServerEndpoint::parse(&url).unwrap(), None)
        .await
        .unwrap();
    let account = api
        .login(
            &AccountLogin {
                name: "owner".into(),
                password: "long-test-password".into(),
            },
            true,
        )
        .await
        .unwrap();
    let second = api
        .login(
            &AccountLogin {
                name: "owner".into(),
                password: "long-test-password".into(),
            },
            false,
        )
        .await
        .unwrap();
    let (host_key, host) = device("Host", api.server());
    let (controller_key, controller) = device("Controller", api.server());
    let host_registration = api.register(&host, &host_key).await.unwrap();
    let controller_registration = api.register(&controller, &controller_key).await.unwrap();
    api.bind(&host_registration.lease, &host, &host_key, &account.token)
        .await
        .unwrap();
    api.bind(
        &controller_registration.lease,
        &controller,
        &controller_key,
        &second.token,
    )
    .await
    .unwrap();
    let permission = Permissions {
        control: true,
        ..Default::default()
    };
    let request = JoinRequest {
        controller: controller_registration.lease.clone(),
        account_token: second.token.clone(),
        target: JoinTarget::Managed {
            device: host.identity,
        },
        permissions: permission,
    };
    let offer = api.join(&request, now()).await.unwrap();
    assert!(offer.authorization.grant.same_account_bound);
    let credential = SessionCredential {
        session: offer.authorization.grant.session,
        role: SessionRole::Controller,
        secret: offer.relay_secret.clone(),
    };
    assert!(matches!(
        api.admission(&credential).await.unwrap(),
        Admission::Pending
    ));
    let queue = api.poll(&host_registration.lease, 0).await.unwrap();
    assert_eq!(queue.offers.len(), 1);
    assert!(matches!(
        api.decide(&controller_registration.lease, &offer, Some(permission))
            .await,
        Err(ServiceError::Identity)
    ));
    api.decide(&host_registration.lease, &offer, Some(permission))
        .await
        .unwrap();
    assert!(
        matches!(api.admission(&credential).await.unwrap(),Admission::Approved(p) if p==permission)
    );
    let consume = HostSessionRequest {
        lease: host_registration.lease.clone(),
        session: credential.session,
    };
    let _: Permissions = api.post("session/consume", &consume).await.unwrap();
    assert!(
        api.post::<_, Permissions>("session/consume", &consume)
            .await
            .is_err()
    );
    let with_audio = Permissions {
        audio: true,
        ..permission
    };
    // A same-account upgrade needs its own explicit decision. Confirm that
    // denying one request cannot revoke the original desktop admission.
    for decision in [None, Some(with_audio)] {
        let upgrade = api
            .join(
                &JoinRequest {
                    target: JoinTarget::ManagedConfirmed {
                        device: host.identity,
                    },
                    permissions: with_audio,
                    ..request.clone()
                },
                now(),
            )
            .await
            .unwrap();
        let pending = SessionCredential {
            session: upgrade.authorization.grant.session,
            role: SessionRole::Controller,
            secret: upgrade.relay_secret.clone(),
        };
        assert_ne!(pending.session, credential.session);
        assert!(!upgrade.authorization.grant.same_account_bound);
        assert!(matches!(
            api.admission(&pending).await.unwrap(),
            Admission::Pending
        ));
        api.decide(&host_registration.lease, &upgrade, decision)
            .await
            .unwrap();
        let admission = api.admission(&pending).await.unwrap();
        match decision {
            Some(approved) => assert!(matches!(admission, Admission::Approved(p) if p == approved)),
            None => assert!(matches!(admission, Admission::Denied)),
        }
        assert!(matches!(
            api.admission(&credential).await.unwrap(),
            Admission::Approved(p) if p == permission
        ));
    }
    let code_offer = api
        .join(
            &JoinRequest {
                target: JoinTarget::Code {
                    number: host_registration.number.clone(),
                    pin: host_registration.pin.clone(),
                },
                ..request.clone()
            },
            now(),
        )
        .await
        .unwrap();
    assert!(!code_offer.authorization.grant.same_account_bound);
    let forged = DeviceDescriptor {
        identity: host.identity,
        ..controller.clone()
    };
    assert!(api.register(&forged, &controller_key).await.is_err());
    let c: Challenge = api
        .post(
            "device/challenge",
            &ChallengeRequest {
                device: controller.identity,
                signing_key: controller.signing_key,
                purpose: ProofPurpose::Register,
            },
        )
        .await
        .unwrap();
    let r = RegisterDevice {
        device: controller.clone(),
        proof: DeviceProof::sign(
            c,
            ProofPurpose::Register,
            &controller,
            None,
            &controller_key,
        )
        .unwrap(),
    };
    let _: Registration = api.post("device/register", &r).await.unwrap();
    assert!(
        api.post::<_, Registration>("device/register", &r)
            .await
            .is_err()
    );
    assert!(matches!(
        api.admission(&credential).await.unwrap(),
        Admission::RegistrationExpired
    ));
    let fresh = api.register(&controller, &controller_key).await.unwrap();
    let changed = api
        .join(
            &JoinRequest {
                controller: fresh.lease.clone(),
                ..request
            },
            now(),
        )
        .await
        .unwrap();
    let changed_credential = SessionCredential {
        session: changed.authorization.grant.session,
        role: SessionRole::Controller,
        secret: changed.relay_secret,
    };
    api.post_empty(
        "account/logout",
        &AccountCredential {
            token: second.token,
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        api.admission(&changed_credential).await.unwrap(),
        Admission::Expired
    ));
    server.abort();
}
