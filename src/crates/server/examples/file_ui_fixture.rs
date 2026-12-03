//! Isolated loopback fixture for the unmodified Release client's file UI.
//! Real account/DPAPI, grants, QUIC/Noise and filesystem. No production hooks.
#[cfg(windows)]
#[tokio::main(flavor = "multi_thread", worker_threads = 4)]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let mut args = std::env::args().skip(1);
    if let Some(mode) = args.next() {
        if mode != "--request-lan" {
            return Err("unknown fixture mode".into());
        }
        let number = args.next().ok_or("expected owned LAN number")?;
        let pin = args.next().ok_or("expected owned LAN pin")?;
        if args.next().is_some() {
            return Err("unexpected fixture argument".into());
        }
        return request_lan(number, pin).await;
    }
    use foldvia_core::{
        ServerEndpoint, Settings,
        bulk::{BulkGate, BulkRate},
        files::FileService,
        identity::DeviceProfile,
        peer::PeerNode,
        service::ServiceClient,
    };
    use foldvia_protocol::signaling::{AccountLogin, ConfigureDevice, StreamPurpose};
    use foldvia_server::{AppState, Store, router};
    use std::{path::PathBuf, sync::Arc};
    use tokio::task::JoinSet;
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../verification/gui")
        .join(format!(
            "file-ui-{}",
            hex::encode(rand::random::<[u8; 6]>())
        ));
    std::fs::create_dir_all(&root)?;
    let root = root.canonicalize()?;
    let files = root.join("files");
    let downloads = root.join("downloads");
    let client = root.join("client");
    for p in [&files, &downloads, &client] {
        std::fs::create_dir_all(p)?;
    }
    std::fs::write(
        files.join("owned-fixture.bin"),
        vec![0x59; 4 * 1024 * 1024 + 7],
    )?;
    // Leave enough time for interactive observation and a separate cancel click.
    std::fs::write(
        files.join("cancel-fixture.bin"),
        vec![0x3c; 16 * 1024 * 1024 + 3],
    )?;
    // 27 entries span four production directory pages; the first and last
    // small files can both be downloaded to verify the accumulated UI model.
    for index in 0..25 {
        std::fs::write(
            files.join(format!("page-{index:02}.txt")),
            format!("owned-page-{index:02}"),
        )?;
    }
    let state = AppState::new(Store::from_connection(
        rusqlite::Connection::open_in_memory()?,
    )?);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = ServerEndpoint::parse(&format!("http://{}", listener.local_addr()?))?;
    let server = tokio::spawn(async move { axum::serve(listener, router(state)).await });
    let api = ServiceClient::connect(endpoint.clone(), None).await?;
    let account = api
        .login(
            &AccountLogin {
                name: "file-ui-fixture".into(),
                password: "isolated-local-fixture-password".into(),
            },
            true,
        )
        .await?;
    let host = Arc::new(
        PeerNode::start(
            api.clone(),
            DeviceProfile::server(&root.join("host"), &endpoint, &api)?,
            "Owned file UI fixture".into(),
            "127.0.0.1:0".parse()?,
        )
        .await?,
    );
    host.profile()
        .bind(&api, &host.lease, &host.descriptor, &account)
        .await?;
    api.post_empty(
        "device/configure",
        &ConfigureDevice {
            lease: host.lease.clone(),
            allow_incoming: true,
            account_control: true,
        },
    )
    .await?;
    // The account belongs only to this ephemeral local server. The GUI loads
    // it through the normal protected-credential path; no login UI automation.
    let client_account = api
        .login(
            &AccountLogin {
                name: "file-ui-fixture".into(),
                password: "isolated-local-fixture-password".into(),
            },
            false,
        )
        .await?;
    let client_profile = DeviceProfile::server(&client, &endpoint, &api)?;
    client_profile.save_account(Some(&client_account))?;
    let client_identity = client_profile.identity();
    foldvia_platform::save_settings(
        &client.join("settings.json"),
        &Settings {
            selected: endpoint.clone(),
            saved_servers: vec![endpoint],
            ..Default::default()
        },
    )?;
    let manifest = serde_json::json!({"profile":client,"remote_directory":files,"download_directory":downloads,"payload_bytes":4*1024*1024+7,"host_payload_budget_bytes_per_second":256*1024,"scope":"loopback real server/peer and owned synthetic file; not a network performance benchmark"});
    std::fs::write(
        root.join("manifest.json"),
        serde_json::to_vec_pretty(&manifest)?,
    )?;
    println!("{}", root.join("manifest.json").display());
    let mut jobs: JoinSet<Result<(), Box<dyn std::error::Error + Send + Sync>>> = JoinSet::new();
    let node = host.clone();
    jobs.spawn(async move {
        loop {
            for offer in node.api().poll(&node.lease, 2).await?.offers {
                // Explicit fixture consent only for its own client and files.
                let files_only = foldvia_protocol::Permissions {
                    files: true,
                    ..Default::default()
                };
                let allow = offer.authorization.grant.controller == client_identity
                    && offer.authorization.grant.permissions == files_only;
                node.api()
                    .decide(&node.lease, &offer, allow.then_some(files_only))
                    .await?;
            }
        }
    });
    let node = host.clone();
    jobs.spawn(async move {
        let mut sessions = JoinSet::new();
        loop {
            tokio::select! {
                peer = node.accept() => {
                    let peer = Arc::new(peer?);
                    sessions.spawn(async move {
                        let gate = Arc::new(BulkGate::quic_only());
                        gate.update(BulkRate::Limited(256 * 1024)).unwrap();
                        let mut streams = JoinSet::new();
                        loop {
                            tokio::select! {
                                _ = peer.connection.closed() => break,
                                stream = peer.accept_stream(StreamPurpose::Files),
                                    if streams.len() < foldvia_transport::MAX_BIDI_STREAMS - 1 => {
                                    let stream = stream?;
                                    let permissions = peer.permissions();
                                    let gate = gate.clone();
                                    streams.spawn(async move {
                                        FileService::default().serve(stream, permissions, gate).await
                                    });
                                }
                                Some(result) = streams.join_next(), if !streams.is_empty() => {
                                    if let Err(error) = result? {
                                        // A transfer can report an error after sending the
                                        // terminal reply. Keep that diagnostic observable.
                                        eprintln!("owned file stream ended: {error}");
                                    }
                                }
                            }
                        }
                        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
                    });
                }
                Some(result) = sessions.join_next(), if !sessions.is_empty() => { result??; }
            }
        }
    });
    tokio::select! {_=tokio::signal::ctrl_c()=>{},ended=jobs.join_next()=>{ended.ok_or("fixture task ended")???;}}
    let _ = api.post_empty("device/unregister", &host.lease).await;
    host.shutdown();
    jobs.abort_all();
    while jobs.join_next().await.is_some() {}
    server.abort();
    Ok(())
}
/// Sends one real, file-only request to an explicitly selected owned UI client.
/// The operator rejects it; no test-only state enters the production client.
#[cfg(windows)]
async fn request_lan(
    number: String,
    pin: String,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    use foldvia_core::{
        Settings,
        application::{self, Command},
    };
    use foldvia_protocol::signaling::JoinTarget;
    use std::{path::PathBuf, time::Duration};
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../verification/gui")
        .join(format!(
            "lan-ui-request-{}",
            hex::encode(rand::random::<[u8; 6]>())
        ));
    let (controller, mut views) = application::start(
        root,
        Settings {
            lan_only: true,
            block_incoming: true,
            ..Default::default()
        },
        "Owned UI consent verification".into(),
    );
    let result = tokio::time::timeout(Duration::from_secs(45), async {
        views.wait_for(|s| s.online && !s.busy).await?;
        controller
            .submit(Command::Connect(JoinTarget::Code { number, pin }))
            .await?;
        views.wait_for(|s| s.busy).await?;
        let state = views.wait_for(|s| !s.busy).await?.clone();
        if !state.sessions.is_empty() {
            return Err("owned UI unexpectedly approved the request".into());
        }
        println!("LAN request ended without access: {}", state.status);
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
    })
    .await;
    controller.shutdown().await?;
    result?
}
#[cfg(not(windows))]
fn main() {
    eprintln!("This fixture requires the Windows client and protected credential store.");
}
