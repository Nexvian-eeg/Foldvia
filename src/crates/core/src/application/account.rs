//! The actor owns login intent independently of its current network registration.
use super::*;

#[derive(Clone)]
pub(super) enum LoginState {
    RestoreSaved,
    SignedOut,
    SignedIn {
        credential: AccountSession,
        profile: Arc<DeviceProfile>,
    },
}
impl LoginState {
    pub(super) fn credential(&self) -> Option<&AccountSession> {
        match self {
            Self::SignedIn { credential, .. } => Some(credential),
            _ => None,
        }
    }
    pub(super) fn restore(
        self,
        profile: &DeviceProfile,
    ) -> Result<Option<AccountSession>, IdentityError> {
        match self {
            Self::RestoreSaved => profile.account(),
            Self::SignedOut => Ok(None),
            Self::SignedIn { credential, .. } => Ok(Some(credential)),
        }
    }
    pub(super) fn verified(
        credential: Option<AccountSession>,
        profile: Arc<DeviceProfile>,
    ) -> Self {
        match credential {
            Some(credential) => Self::SignedIn {
                credential,
                profile,
            },
            None => Self::SignedOut,
        }
    }
}
pub(super) fn signed_out_message(
    remote_error: Option<String>,
    storage_error: Option<String>,
) -> String {
    let mut message = "本机已退出账号。".to_owned();
    if let Some(error) = remote_error {
        message.push_str(&format!("服务器令牌撤销未确认：{error}。"));
    }
    if let Some(error) = storage_error {
        message.push_str(&format!("保存凭据清理失败：{error}。"));
    }
    message
}
impl Actor {
    pub(super) fn login_account(
        &mut self,
        node: Arc<PeerNode>,
        name: String,
        password: String,
        create: bool,
        remember: bool,
    ) {
        self.snapshot.busy = true;
        self.jobs.spawn(async move {
            Event::Operation(
                async {
                    let account = node
                        .api()
                        .login(&AccountLogin { name, password }, create)
                        .await
                        .map_err(error)?;
                    let result = async {
                        node.profile()
                            .bind(node.api(), &node.lease, &node.descriptor, &account)
                            .await
                            .map_err(error)?;
                        node.profile()
                            .save_account(if remember { Some(&account) } else { None })
                            .map_err(error)?;
                        Ok(Outcome::Login(account.clone(), node.profile.clone()))
                    }
                    .await;
                    if result.is_err() {
                        let _ = node
                            .api()
                            .post_empty(
                                "account/logout",
                                &AccountCredential {
                                    token: account.token,
                                },
                            )
                            .await;
                    }
                    result
                }
                .await,
            )
        });
    }
    pub(super) fn logout(&mut self) {
        if self.snapshot.busy && self.node.is_some() {
            self.snapshot.status = "请等待当前操作完成。".into();
            return;
        }
        let Some((credential, storage_error)) = self.clear_login() else {
            return;
        };
        let Some(node) = self.node.clone() else {
            self.close_scope();
            self.snapshot.busy = false;
            self.snapshot.status = signed_out_message(Some("当前连接不可用".into()), storage_error);
            return;
        };
        self.snapshot.busy = true;
        self.snapshot.status = "本机已退出账号，正在确认服务器令牌撤销…".into();
        self.jobs.spawn(async move {
            let remote_error = match node
                .api()
                .post_empty(
                    "account/logout",
                    &AccountCredential {
                        token: credential.token,
                    },
                )
                .await
            {
                Ok(()) | Err(ServiceError::Rejected(401)) => None,
                Err(error) => Some(error.to_string()),
            };
            Event::Operation(Ok(Outcome::Logout {
                remote_error,
                storage_error,
            }))
        });
    }
    pub(super) fn expire_login(&mut self) {
        if let Some((_, storage_error)) = self.clear_login() {
            self.snapshot.status = signed_out_message(None, storage_error);
            self.snapshot.status.push_str("登录已失效，请重新登录。");
        }
    }
    fn clear_login(&mut self) -> Option<(AccountSession, Option<String>)> {
        self.login.credential()?;
        let LoginState::SignedIn {
            credential,
            profile,
        } = std::mem::replace(&mut self.login, LoginState::SignedOut)
        else {
            return None;
        };
        self.cancel_recovery();
        self.recovery = None;
        self.recovery_generation = self.recovery_generation.wrapping_add(1);
        self.snapshot.devices.clear();
        self.sessions.retain(|_, session| {
            if !session.view.incoming {
                session.abort.abort();
                false
            } else {
                true
            }
        });
        // Erase this tiny protected record before a network request or scope
        // cancellation can interrupt logout. SignedOut forbids reloading it.
        let storage_error = profile.save_account(None).err().map(error);
        Some((credential, storage_error))
    }
}
