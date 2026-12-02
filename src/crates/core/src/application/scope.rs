//! Application scope; state remains owned by Actor.
use super::*;

impl Actor {
    pub(super) fn sync_policy(&mut self) {
        let allow = !self.settings.block_incoming;
        if self.policy_update.is_some() || self.policy_confirmed == Some(allow) {
            return;
        }
        let Some(node) = self.node.clone() else {
            return;
        };
        self.policy_update = Some(allow);
        self.jobs.spawn(async move {
            Event::Policy(
                allow,
                node.api()
                    .post_empty(
                        "device/configure",
                        &ConfigureDevice {
                            lease: node.lease.clone(),
                            allow_incoming: allow,
                            account_control: true,
                        },
                    )
                    .await,
            )
        });
    }
    pub(super) fn close_scope(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.jobs.abort_all();
        self.jobs = JoinSet::new();
        self.policy_update = None;
        self.policy_confirmed = None;
        if let Some(node) = self.node.take() {
            node.shutdown();
        }
        if let Some(lan) = self.lan.take() {
            lan.shutdown();
        }
        self.lan_pending.clear();
        self.routing.clear();
        self.pending.clear();
        self.handshakes = 0;
        self.rotating = false;
        self.sessions.clear();
        self.recovering.clear();
        self.registration_retry = None;
        self.login = LoginState::SignedOut;
        self.recovery = None;
        self.recovery_generation = self.recovery_generation.wrapping_add(1);
        while self.events_rx.try_recv().is_ok() {}
        self.snapshot.online = false;
        self.snapshot.number.clear();
        self.snapshot.pin.clear();
        self.snapshot.local_device = None;
        self.snapshot.devices.clear();
    }
    pub(super) fn begin_scope(&mut self) {
        self.start_scope(LoginState::RestoreSaved, None);
    }
    pub(super) fn refresh_registration(&mut self) {
        if self.settings.lan_only {
            self.start_scope(self.login.clone(), None);
            return;
        }
        let pending = self.pause_for_registration();
        let mut retry = self
            .registration_retry
            .take()
            .unwrap_or_else(registration::Retry::new);
        if let Some(deadline) = pending.values().map(|p| p.deadline()).max() {
            retry.deadline = retry.deadline.min(deadline);
        }
        let deadline = Some(retry.deadline);
        self.start_scope(self.login.clone(), deadline);
        self.recovering = pending;
        self.registration_retry = Some(retry);
    }
    pub(super) fn start_scope(
        &mut self,
        login: LoginState,
        deadline: Option<tokio::time::Instant>,
    ) {
        self.close_scope();
        self.login = login.clone();
        let Some(endpoint) = self.settings.active_server().cloned() else {
            self.snapshot.busy = true;
            self.snapshot.status = "正在启用局域网独立远程协助…".into();
            let (root, name, blocked) = (
                self.root.clone(),
                self.name.clone(),
                self.settings.block_incoming,
            );
            self.jobs.spawn(async move {
                Event::LanStarted(
                    async {
                        let profile = DeviceProfile::lan(&root).map_err(error)?;
                        let (tx, rx) = mpsc::channel(16);
                        let lan = crate::lan::LanNode::start(
                            profile,
                            name,
                            "[::]:0".parse().map_err(error)?,
                            crate::lan::DISCOVERY_PORT,
                            blocked,
                            tx,
                        )
                        .await
                        .map_err(error)?;
                        Ok((lan, rx))
                    }
                    .await,
                )
            });
            return;
        };
        let deadline = deadline.unwrap_or_else(|| {
            let retry = registration::Retry::new();
            let deadline = retry.deadline;
            self.registration_retry = Some(retry);
            deadline
        });
        self.snapshot.busy = true;
        self.snapshot.status = "正在连接服务并启用远程协助…".into();
        let (root, name, blocked) = (
            self.root.clone(),
            self.name.clone(),
            self.settings.block_incoming,
        );
        self.jobs.spawn(async move {
            let start = registration::start(root, endpoint, name, blocked, login);
            Event::Started(
                tokio::time::timeout_at(deadline, start)
                    .await
                    .unwrap_or(Err(registration::Failure::Deadline)),
            )
        });
    }

    pub(super) fn poll(&mut self, delay: Duration) {
        if let Some(node) = self.node.clone() {
            let wait_seconds = if self.pending.is_empty() { 15 } else { 0 };
            let pending: Vec<_> = self.pending.keys().copied().collect();
            self.jobs.spawn(async move {
                tokio::time::sleep(delay).await;
                let result = node.api().poll(&node.lease, wait_seconds).await;
                let mut ended = Vec::new();
                if let Ok(queue) = &result {
                    for id in pending {
                        // Absence from a byte-bounded page is not cancellation.
                        // Reconcile only missing local prompts against authority;
                        // the common case needs no extra request or local timer.
                        if queue.offers.iter().any(|o| o.authorization.grant.session == id) {
                            continue;
                        }
                        match node.api().host_admission(&node.lease, id).await {
                            Ok(Admission::Pending) => {}
                            Ok(_) => ended.push(id),
                            // Poll just authenticated this lease. The host
                            // inspection API returns 401 when a cancelled
                            // session record no longer exists as well.
                            Err(ServiceError::Rejected(401)) => ended.push(id),
                            Err(error) => tracing::debug!(?id, %error, "pending consent reconciliation unavailable"),
                        }
                    }
                }
                Event::Poll(result, ended)
            });
        }
    }
    pub(super) fn accept(&mut self) {
        if let Some(lan) = self.lan.clone() {
            self.jobs
                .spawn(async move { Event::Incoming(lan.incoming().await.map_err(error)) });
        }
        if let Some(node) = self.node.clone() {
            self.jobs
                .spawn(async move { Event::Incoming(node.incoming().await.map_err(error)) });
        }
    }
}
