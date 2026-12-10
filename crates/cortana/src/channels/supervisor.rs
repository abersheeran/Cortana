use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use cortana_channel_telegram::{Client, PollError, PollStatus};
use cortana_core::BoxError;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::{
    sync::{Mutex as AsyncMutex, oneshot},
    task::JoinHandle,
    time,
};

use super::{
    Channel, Host, Observer, TELEGRAM, Telegram,
    lark_slot::{LarkSlot, verify_lark},
    lease::{Holder, Lease},
    now,
    processes::{self, Processes},
};
use crate::{
    app::App,
    claude_prompts::Owners,
    config::TelegramSetup,
    config_write::{self, ChannelError, Update},
    lark::LARK,
    owner_scope::TelegramPolicy,
};

const EXTERNAL_RECHECK: Duration = Duration::from_secs(2);
const HEALTHY: Duration = Duration::from_secs(300);
const MAX_BACKOFF: Duration = Duration::from_secs(60);
const VERIFY_TIMEOUT: Duration = Duration::from_secs(15);

/// Channel slots and their lifecycle, shared by desktop and standalone hosts.
pub(crate) struct Channels {
    app: Arc<App>,
    shared: Arc<Slot>,
    lark: LarkSlot,
    data_dir: PathBuf,
    config_path: PathBuf,
    host: Host,
    processes: Processes,
    worker: AsyncMutex<Option<Session>>,
    edits: AsyncMutex<()>,
}

pub(super) struct Session {
    stop: Option<oneshot::Sender<StopReason>>,
    task: JoinHandle<Result<(), BoxError>>,
}

/// Whether a slot stops for process exit or a configuration change.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum StopReason {
    Shutdown,
    Reload,
}

impl Session {
    fn request_stop(&mut self, reason: StopReason) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(reason);
        }
    }

    pub(super) fn spawn<F>(run: impl FnOnce(oneshot::Receiver<StopReason>) -> F) -> Self
    where
        F: Future<Output = Result<(), BoxError>> + Send + 'static,
    {
        let (stop, stopped) = oneshot::channel();
        Self {
            stop: Some(stop),
            task: tokio::spawn(run(stopped)),
        }
    }

    pub(super) async fn stop(worker: &mut Option<Self>, reason: StopReason) {
        if let Some(session) = worker.as_mut() {
            session.request_stop(reason);
            let _ = (&mut session.task).await;
            *worker = None;
        }
    }

    pub(super) async fn until(
        worker: &mut Option<Self>,
        shutdown: impl Future<Output = ()>,
        disabled: &str,
    ) -> Result<(), BoxError> {
        let session = worker.as_mut().ok_or(disabled)?;
        let result = tokio::select! {
            biased;
            result = &mut session.task => result,
            () = shutdown => {
                session.request_stop(StopReason::Shutdown);
                (&mut session.task).await
            }
        };
        *worker = None;
        result?
    }
}

impl Channels {
    /// Create the supervisor with the config resolved at application startup.
    pub(crate) fn new(
        app: Arc<App>,
        owners: Arc<Owners>,
        host: Host,
        data_dir: PathBuf,
        config_path: PathBuf,
        settings: Option<TelegramSetup>,
    ) -> Self {
        // Cross-channel OWNER_SPACE sharing is only safe within a single process holding the
        // Telegram lease (Host::Desktop). Standalone CLI and external/unhosted states stay isolated.
        app.owner_scope.set_policy(TelegramPolicy::default());
        Self {
            lark: LarkSlot::new(app.clone(), owners.clone(), host, data_dir.clone()),
            app,
            shared: Arc::new(Slot {
                owners,
                inner: Mutex::new(Info::new(settings)),
                policy_lock: AsyncMutex::default(),
            }),
            data_dir,
            config_path,
            host,
            processes: processes::ps,
            worker: AsyncMutex::default(),
            edits: AsyncMutex::default(),
        }
    }

    /// Inject a process listing without running ps.
    #[cfg(test)]
    pub(crate) fn with_processes(mut self, processes: Processes) -> Self {
        self.processes = processes;
        self
    }

    /// Start the slot if the matching configuration is enabled.
    pub(crate) async fn start(&self) {
        self.app.owner_scope.warm(&self.app.topics).await;
        {
            let mut worker = self.worker.lock().await;
            if worker.is_none() {
                *worker = self.spawn();
            }
        }
        if self.host == Host::Desktop {
            self.lark.start().await;
        }
    }

    /// Shut down the hosted channel slots.
    pub(crate) async fn shutdown(&self) {
        tokio::join!(self.stop_telegram(), self.lark.shutdown());
    }

    async fn stop_telegram(&self) {
        Session::stop(&mut *self.worker.lock().await, StopReason::Shutdown).await;
        if self.host == Host::Desktop {
            let _policy_guard = self.shared.policy_lock.lock().await;
            self.shared.inner.lock().unwrap().lease_held = false;
            self.app
                .set_telegram_policy(TelegramPolicy::default())
                .await;
        }
        let mut info = self.shared.inner.lock().unwrap();
        if !matches!(
            info.phase,
            Phase::Disabled | Phase::Conflict | Phase::Failed
        ) {
            self.shared.publish(
                &mut info,
                Phase::Disabled,
                "Telegram 已停止。",
                None,
                None,
                None,
            );
        }
    }

    /// Run only the Telegram slot until it exits or the host receives a shutdown signal.
    pub(crate) async fn run_cli(&self, shutdown: impl Future<Output = ()>) -> Result<(), BoxError> {
        self.start().await;
        Session::until(
            &mut *self.worker.lock().await,
            shutdown,
            "Telegram is disabled",
        )
        .await
    }

    /// Run only the Lark slot until it exits or the host receives a shutdown signal.
    pub(crate) async fn run_lark_cli(
        &self,
        shutdown: impl Future<Output = ()>,
    ) -> Result<(), BoxError> {
        self.lark.run_cli(shutdown).await
    }

    fn spawn(&self) -> Option<Session> {
        if !self.shared.inner.lock().unwrap().enabled() {
            return None;
        }
        Some(Session::spawn(|stopped| {
            Supervisor {
                app: self.app.clone(),
                slot: self.shared.clone(),
                data_dir: self.data_dir.clone(),
                config_path: self.config_path.clone(),
                host: self.host,
                processes: self.processes,
            }
            .run(stopped)
        }))
    }

    /// Brief channel state for ready and status.
    pub(crate) fn summary(&self) -> Value {
        Value::Array(self.channel_list().into_iter().map(|item| json!({
            "name": item["name"], "label": item["label"], "configured": item["configured"],
            "enabled": item["enabled"], "state": item["state"],
        })).collect())
    }

    /// Read the revision and compare the saved channel section with the applied settings.
    pub(crate) async fn list(&self) -> Result<Value, ChannelError> {
        let _edit = self.edits.lock().await;
        let disk = self.read_disk().await?;
        let mut response = json!({"revision": disk.revision});
        match disk.telegram {
            Ok(settings) => {
                let mut info = self.shared.inner.lock().unwrap();
                info.pending_reload = info.config != settings;
            }
            Err(error) => response["config_error"] = json!(error.message),
        }
        match disk.lark {
            Ok(settings) => self.lark.observe_disk(settings),
            Err(error) => response["config_error"] = json!(error.message),
        }
        response["channels"] = json!(self.channel_list());
        Ok(response)
    }

    /// Validate, optionally verify and save an edit before applying it.
    pub(crate) async fn update(&self, update: Update) -> Result<Value, ChannelError> {
        validate_name(&update.name)?;
        let lark = update.name == LARK;
        let _edit = self.edits.lock().await;
        let path = self.config_path.clone();
        let prepared = tokio::task::spawn_blocking(move || config_write::prepare(&path, update))
            .await
            .map_err(|_| ChannelError::invalid("无法准备通道配置。"))??;
        if prepared.verify_token
            && let Some(settings) = &prepared.telegram
        {
            verify(settings).await?;
        }
        if prepared.verify_lark
            && let Some(settings) = &prepared.lark
        {
            verify_lark(settings).await?;
        }
        let path = self.config_path.clone();
        let (revision, prepared) = tokio::task::spawn_blocking(move || {
            let revision = prepared.commit(&path)?;
            Ok::<_, ChannelError>((revision, prepared))
        })
        .await
        .map_err(|_| ChannelError::invalid("无法保存通道配置。"))??;
        let channel = if lark {
            self.lark.apply(prepared.lark, false).await;
            self.lark.snapshot()
        } else {
            self.apply(prepared.telegram, false).await;
            self.shared.snapshot()
        };
        Ok(json!({"revision": revision, "channel": channel}))
    }

    /// Reload a channel section from disk and retry it, including a terminal failure.
    pub(crate) async fn restart(&self, name: &str) -> Result<Value, ChannelError> {
        validate_name(name)?;
        let _edit = self.edits.lock().await;
        let disk = self.read_disk().await?;
        let channel = if name == LARK {
            self.lark.apply(disk.lark?, true).await;
            self.lark.snapshot()
        } else {
            self.apply(disk.telegram?, true).await;
            self.shared.snapshot()
        };
        Ok(json!({"revision": disk.revision, "channel": channel}))
    }

    async fn read_disk(&self) -> Result<config_write::Disk, ChannelError> {
        let path = self.config_path.clone();
        tokio::task::spawn_blocking(move || config_write::read(&path))
            .await
            .map_err(|_| ChannelError::invalid("无法读取通道配置。"))
    }

    async fn apply(&self, settings: Option<TelegramSetup>, force: bool) {
        let mut worker = self.worker.lock().await;
        let policy = TelegramPolicy::from_setup(settings.as_ref());
        let next_enabled = settings.as_ref().is_some_and(|new| new.enabled);
        let next_has_allowed = settings
            .as_ref()
            .is_some_and(|new| new.enabled && !new.allowed_users.is_empty());
        let allowed = settings
            .as_ref()
            .map(|settings| settings.allowed_users.clone())
            .unwrap_or_default();
        let (
            restart,
            lease_held,
            old_had_allowed,
            removed_users,
            added_users,
            old_owner,
            demoted_owner,
        ) = {
            let mut info = self.shared.inner.lock().unwrap();
            let old_policy = TelegramPolicy::from_setup(info.config.as_ref());
            let old_had_allowed = info
                .config
                .as_ref()
                .is_some_and(|old| old.enabled && !old.allowed_users.is_empty());
            let removed_users: Vec<i64> = info
                .config
                .iter()
                .flat_map(|old| &old.allowed_users)
                .copied()
                .filter(|uid| {
                    settings
                        .as_ref()
                        .is_none_or(|new| !new.enabled || !new.allowed_users.contains(uid))
                })
                .collect();
            let added_users: Vec<i64> = settings
                .iter()
                .filter(|new| new.enabled)
                .flat_map(|new| &new.allowed_users)
                .copied()
                .filter(|uid| {
                    info.config
                        .as_ref()
                        .is_none_or(|old| !old.enabled || !old.allowed_users.contains(uid))
                })
                .collect();
            let old_owner = old_policy.single_owner();
            let demoted_owner = old_owner.filter(|old_owner| {
                policy.single_owner() != Some(*old_owner) && !removed_users.contains(old_owner)
            });
            let restart = force
                || match (&info.config, &settings) {
                    (Some(old), Some(new)) if old != new => {
                        old.token != new.token
                            || old.api_base != new.api_base
                            || old.enabled != new.enabled
                            || matches!(info.phase, Phase::Conflict | Phase::Failed)
                    }
                    _ => info.config != settings,
                };
            if !restart {
                if let (Some(client), Some(settings)) = (&info.client, &settings) {
                    client.set_allowed_users(settings.allowed_users.clone());
                }
                info.config = settings.clone();
                info.pending_reload = false;
            } else if (!next_has_allowed || !removed_users.is_empty())
                && let Some(client) = &info.client
            {
                let remaining = settings
                    .as_ref()
                    .filter(|new| new.enabled)
                    .map(|new| new.allowed_users.clone())
                    .unwrap_or_default();
                client.set_allowed_users(remaining);
                if !next_enabled {
                    client.stop_sending();
                }
            }
            (
                restart,
                info.lease_held,
                old_had_allowed,
                removed_users,
                added_users,
                old_owner,
                demoted_owner,
            )
        };
        if restart {
            // Enforce policy revocation/demotion BEFORE `join_stopped` (which otherwise drains up
            // to 10s), and without ever blocking on `route_lock`.
            if self.host == Host::Desktop && (!next_enabled || old_owner != policy.single_owner()) {
                let _policy_guard = self.shared.policy_lock.lock().await;
                self.app
                    .apply_telegram_policy(TelegramPolicy::default())
                    .await;
            }
            if !next_has_allowed {
                self.app.hub.cancel_prefix(&self.app, "telegram:").await;
            } else {
                for uid in &removed_users {
                    let channel = format!("telegram:{uid}");
                    self.app.hub.cancel_conversation(&self.app, &channel).await;
                }
                if !removed_users.is_empty() {
                    self.app
                        .hub
                        .cancel_unauthorized_telegram(&self.app, &allowed)
                        .await;
                }
                if let Some(old_owner) = demoted_owner {
                    self.app
                        .hub
                        .cancel_owner_channel(&self.app, &format!("telegram:{old_owner}"))
                        .await;
                } else if let Some(old_owner) = old_owner
                    && policy.single_owner() != Some(old_owner)
                {
                    self.app
                        .hub
                        .clear_clarifications_for_channel(
                            &self.app,
                            &format!("telegram:{old_owner}"),
                        )
                        .await;
                }
            }
            if !next_has_allowed || !removed_users.is_empty() || demoted_owner.is_some() {
                self.app.live.reconcile().await;
            }
            Session::stop(&mut worker, StopReason::Reload).await;
            {
                let mut info = self.shared.inner.lock().unwrap();
                info.config = settings;
                info.pending_reload = false;
                info.lease_held = false;
                let (phase, detail) = if info.enabled() {
                    (Phase::Starting, "Telegram 正在启动。")
                } else {
                    (Phase::Disabled, "Telegram 已停用。")
                };
                self.shared
                    .publish(&mut info, phase, detail, None, None, None);
            }
            if self.host == Host::Desktop {
                let _policy_guard = self.shared.policy_lock.lock().await;
                self.app
                    .apply_telegram_policy(TelegramPolicy::default())
                    .await;
            }
            if !next_has_allowed {
                self.app.hub.cancel_prefix(&self.app, "telegram:").await;
            } else {
                for uid in &removed_users {
                    let channel = format!("telegram:{uid}");
                    self.app.hub.cancel_conversation(&self.app, &channel).await;
                }
                if !removed_users.is_empty() {
                    self.app
                        .hub
                        .cancel_unauthorized_telegram(&self.app, &allowed)
                        .await;
                }
                if let Some(old_owner) = demoted_owner {
                    self.app
                        .hub
                        .cancel_owner_channel(&self.app, &format!("telegram:{old_owner}"))
                        .await;
                } else if let Some(old_owner) = old_owner
                    && policy.single_owner() != Some(old_owner)
                {
                    self.app
                        .hub
                        .clear_clarifications_for_channel(
                            &self.app,
                            &format!("telegram:{old_owner}"),
                        )
                        .await;
                }
            }
            self.app.live.reconcile().await;
            *worker = self.spawn();
        } else {
            let mut policy_changed = false;
            if self.host == Host::Desktop && lease_held {
                let _policy_guard = self.shared.policy_lock.lock().await;
                let active_policy = {
                    let info = self.shared.inner.lock().unwrap();
                    if info.lease_held {
                        TelegramPolicy::from_setup(info.config.as_ref())
                    } else {
                        TelegramPolicy::default()
                    }
                };
                policy_changed = self.app.apply_telegram_policy(active_policy).await;
            }
            if policy_changed || !removed_users.is_empty() || (old_had_allowed && !next_has_allowed)
            {
                self.app.live.reconcile().await;
            }
            if !next_has_allowed {
                self.app.hub.cancel_prefix(&self.app, "telegram:").await;
            } else {
                for uid in &removed_users {
                    let channel = format!("telegram:{uid}");
                    self.app.hub.cancel_conversation(&self.app, &channel).await;
                }
                if !removed_users.is_empty() {
                    self.app
                        .hub
                        .cancel_unauthorized_telegram(&self.app, &allowed)
                        .await;
                }
                if let Some(old_owner) = demoted_owner {
                    self.app
                        .hub
                        .cancel_owner_channel(&self.app, &format!("telegram:{old_owner}"))
                        .await;
                }
                if !old_had_allowed {
                    self.app.hub.resume_prefix("telegram:");
                } else {
                    for uid in &added_users {
                        self.app.hub.resume_conversation(&format!("telegram:{uid}"));
                    }
                }
                if !added_users.is_empty() {
                    self.app.live.reconcile().await;
                }
            }
        }
    }

    fn channel_list(&self) -> Vec<Value> {
        let mut channels = Vec::new();
        if self.host == Host::Desktop {
            channels.push(json!({
                "name": "desktop", "label": "桌面", "configured": true, "enabled": true,
                "state": "running", "detail": "桌面对话可用。", "since": self.shared.inner.lock().unwrap().started,
                "holder": null, "identity": null, "retry_at": null, "pending_reload": false,
                "settings": {"token_set": false, "allowed_users": [], "api_base": null},
                "fields": [], "recent": [],
            }));
        }
        channels.push(self.shared.snapshot());
        channels.push(self.lark.snapshot());
        channels
    }
}

fn validate_name(name: &str) -> Result<(), ChannelError> {
    match name {
        TELEGRAM | LARK => Ok(()),
        "desktop" => Err(ChannelError::invalid("桌面通道为只读。")),
        _ => Err(ChannelError::invalid("未知通道。")),
    }
}

async fn verify(settings: &TelegramSetup) -> Result<(), ChannelError> {
    let config = settings
        .client_config()
        .ok_or_else(|| ChannelError::invalid("请提供 Telegram token。"))?;
    let client =
        Client::new(&config).map_err(|_| ChannelError::invalid("无法创建 Telegram 客户端。"))?;
    match time::timeout(VERIFY_TIMEOUT, client.get_me()).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(PollError::Unauthorized)) => Err(ChannelError::new(
            "token_rejected",
            "Telegram 拒绝了这个 token，请核对后重试。",
        )),
        _ => Err(ChannelError::new(
            "verify_unreachable",
            "无法通过 Telegram 验证 token，请检查网络与 API 地址。",
        )),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Phase {
    Disabled,
    Starting,
    Running,
    Retrying,
    External,
    Conflict,
    Failed,
    Stopping,
}

#[derive(Serialize)]
pub(super) struct Recent {
    pub(super) at: u64,
    pub(super) level: &'static str,
    pub(super) text: String,
}

struct Info {
    config: Option<TelegramSetup>,
    client: Option<Client>,
    lease_held: bool,
    phase: Phase,
    detail: String,
    started: u64,
    since: u64,
    running_since: Option<time::Instant>,
    was_healthy: bool,
    holder: Option<Holder>,
    identity: Option<String>,
    retry_at: Option<u64>,
    pending_reload: bool,
    recent: VecDeque<Recent>,
}

impl Info {
    fn new(config: Option<TelegramSetup>) -> Self {
        let (phase, detail) = if config.as_ref().is_some_and(|config| config.enabled) {
            (Phase::Starting, "Telegram 即将启动。")
        } else {
            (Phase::Disabled, "Telegram 已停用。")
        };
        let started = now();
        Self {
            config,
            client: None,
            lease_held: false,
            phase,
            detail: detail.into(),
            started,
            since: started,
            holder: None,
            identity: None,
            retry_at: None,
            running_since: None,
            was_healthy: false,
            pending_reload: false,
            recent: VecDeque::new(),
        }
    }

    fn healthy(&self) -> bool {
        self.was_healthy
            || self
                .running_since
                .is_some_and(|since| since.elapsed() >= HEALTHY)
    }

    fn enabled(&self) -> bool {
        self.config.as_ref().is_some_and(|config| config.enabled)
    }

    fn snapshot(&self) -> Value {
        let mut users = self
            .config
            .iter()
            .flat_map(|config| &config.allowed_users)
            .copied()
            .collect::<Vec<_>>();
        users.sort_unstable();
        json!({
            "name": TELEGRAM, "label": "Telegram", "configured": self.config.is_some(),
            "enabled": self.enabled(), "state": self.phase, "detail": self.detail, "since": self.since,
            "holder": self.holder, "identity": self.identity, "retry_at": self.retry_at,
            "pending_reload": self.pending_reload,
            "settings": {
                "token_set": self.config.as_ref().is_some_and(|config| config.token.is_some()),
                "allowed_users": users,
                "api_base": self.config.as_ref().and_then(|config| config.api_base.as_deref()),
            },
            "fields": [
                {"key": "token", "kind": "secret", "label": "Bot token", "required": true,
                 "help": "启用 Telegram 时需要 BotFather 提供的 token。"},
                {"key": "allowed_users", "kind": "integer_list", "label": "允许的用户",
                 "help": "留空时拒绝所有用户。"},
                {"key": "api_base", "kind": "url", "label": "Bot API 地址", "advanced": true,
                 "help": "留空时使用 Telegram 官方 Bot API。"},
            ],
            "recent": self.recent,
        })
    }
}

struct Slot {
    owners: Arc<Owners>,
    inner: Mutex<Info>,
    policy_lock: AsyncMutex<()>,
}

impl Slot {
    fn snapshot(&self) -> Value {
        self.inner.lock().unwrap().snapshot()
    }

    fn state(
        &self,
        phase: Phase,
        detail: impl Into<String>,
        holder: Option<Holder>,
        retry_at: Option<u64>,
    ) {
        self.publish(
            &mut self.inner.lock().unwrap(),
            phase,
            detail,
            holder,
            None,
            retry_at,
        );
    }

    fn publish(
        &self,
        info: &mut Info,
        phase: Phase,
        detail: impl Into<String>,
        holder: Option<Holder>,
        identity: Option<String>,
        retry_at: Option<u64>,
    ) {
        let detail = detail.into();
        if info.phase == phase
            && info.detail == detail
            && info.holder == holder
            && info.identity == identity
            && info.retry_at == retry_at
        {
            return;
        }
        let at = now();
        if info.phase != phase {
            info.was_healthy = info.healthy();
            info.since = at;
            info.running_since = (phase == Phase::Running).then(time::Instant::now);
        }
        info.phase = phase;
        info.detail = detail.clone();
        info.holder = holder;
        info.identity = identity;
        info.retry_at = retry_at;
        let level = match phase {
            Phase::Failed | Phase::Conflict => {
                tracing::warn!(channel = TELEGRAM, %detail);
                "error"
            }
            Phase::Retrying => "warn",
            _ => "info",
        };
        if info.recent.len() == 50 {
            info.recent.pop_front();
        }
        info.recent.push_back(Recent {
            at,
            level,
            text: detail,
        });
        if let Some(desktop) = &self.owners.desktop {
            desktop.channel_event(info.snapshot());
        }
    }

    fn connected(&self, channel: &Arc<Telegram>, holder: Holder) {
        let mut info = self.inner.lock().unwrap();
        info.was_healthy = false;
        if let Some(settings) = &info.config {
            channel
                .client
                .set_allowed_users(settings.allowed_users.clone());
        }
        info.client = Some(channel.client.clone());
        self.mount(&mut info, channel, holder);
    }

    fn mount(&self, info: &mut Info, channel: &Arc<Telegram>, holder: Holder) {
        self.owners.set_telegram(Some(channel.clone()));
        self.publish(
            info,
            Phase::Running,
            "Telegram 正在轮询。",
            Some(holder),
            Some(format!("@{}", channel.identity.username())),
            None,
        );
    }

    fn observe(&self, channel: &Arc<Telegram>, holder: Holder, status: PollStatus) -> bool {
        let mut info = self.inner.lock().unwrap();
        match (info.phase, status) {
            (Phase::Retrying, PollStatus::Connected { .. }) => {
                self.mount(&mut info, channel, holder);
                true
            }
            (Phase::Running | Phase::Retrying, PollStatus::Retrying { error, retry_at }) => {
                let changed = info.phase == Phase::Running;
                self.owners.set_telegram(None);
                let identity = info.identity.clone();
                self.publish(
                    &mut info,
                    Phase::Retrying,
                    error,
                    Some(holder),
                    identity,
                    Some(retry_at),
                );
                changed
            }
            _ => false,
        }
    }

    fn unmount(&self, channel: &Telegram, holder: Holder) -> bool {
        let mut info = self.inner.lock().unwrap();
        let healthy = info.healthy();
        self.owners.set_telegram(None);
        channel.client.stop_sending();
        info.client = None;
        let identity = info.identity.clone();
        self.publish(
            &mut info,
            Phase::Stopping,
            "Telegram 正在停止。",
            Some(holder),
            identity,
            None,
        );
        healthy
    }
}

struct Supervisor {
    app: Arc<App>,
    slot: Arc<Slot>,
    data_dir: PathBuf,
    config_path: PathBuf,
    host: Host,
    processes: Processes,
}

enum Attempt {
    Stopped,
    External(Option<Holder>),
    Failed(String),
    Conflict,
    Retry(String, bool),
}

impl Supervisor {
    async fn run(self, mut stop: oneshot::Receiver<StopReason>) -> Result<(), BoxError> {
        let mut backoff = Duration::from_secs(1);
        loop {
            let (phase, detail, holder, wait) = match self.attempt(&mut stop).await {
                Attempt::Stopped => break,
                Attempt::External(holder) => {
                    let message = external_message(holder);
                    if self.host == Host::Cli {
                        return Err(message.into());
                    }
                    (Phase::External, message, holder, EXTERNAL_RECHECK)
                }
                Attempt::Conflict => {
                    self.slot
                        .state(Phase::Conflict, PollError::Conflict.to_string(), None, None);
                    return Ok(());
                }
                Attempt::Failed(message) => {
                    self.slot.state(Phase::Failed, message.clone(), None, None);
                    return if self.host == Host::Cli {
                        Err(message.into())
                    } else {
                        Ok(())
                    };
                }
                Attempt::Retry(message, healthy) => {
                    if healthy {
                        backoff = Duration::from_secs(1);
                    }
                    let wait = backoff;
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                    tracing::warn!(channel = TELEGRAM, error = %message, seconds = wait.as_secs(), "Restarting Telegram");
                    (Phase::Retrying, message, None, wait)
                }
            };
            let retry_at = (phase == Phase::Retrying).then(|| now() + wait.as_millis() as u64);
            self.slot.state(phase, detail, holder, retry_at);
            tokio::select! {
                biased;
                _ = &mut stop => break,
                _ = time::sleep(wait) => (),
            }
        }
        Ok(())
    }

    async fn attempt(&self, stop: &mut oneshot::Receiver<StopReason>) -> Attempt {
        let (_lease, holder) = match Lease::acquire(&self.data_dir, TELEGRAM, self.host) {
            Ok(Lease::Acquired { file, holder }) => (file, holder),
            Ok(Lease::Busy(holder)) => return Attempt::External(holder),
            Err(_) => {
                return Attempt::Retry("无法获取 Telegram 租约，请检查数据目录。".into(), false);
            }
        };
        let processes = self.processes;
        let processes = tokio::select! {
            biased;
            _ = &mut *stop => return Attempt::Stopped,
            result = tokio::task::spawn_blocking(processes) => result,
        };
        match processes {
            Ok(Ok(processes)) => {
                let default = crate::default_config_path();
                if let Some(pid) = processes::legacy_pid(
                    &processes,
                    std::process::id(),
                    &self.config_path,
                    default.as_deref(),
                ) {
                    return Attempt::External(Some(Holder::legacy(pid)));
                }
            }
            _ => return Attempt::Retry("无法检查本机是否有旧版 Telegram 进程。".into(), false),
        }
        self.slot.state(
            Phase::Starting,
            "正在连接 Telegram Bot API。",
            Some(holder),
            None,
        );
        let config = {
            let info = self.slot.inner.lock().unwrap();
            info.config.as_ref().and_then(TelegramSetup::client_config)
        };
        let Some(config) = config else {
            return Attempt::Failed("启用 Telegram 时必须提供 token。".into());
        };
        let Ok(client) = Client::new(&config) else {
            return Attempt::Failed("无法创建 Telegram 客户端。".into());
        };
        client.set_allowed_users(config.allowed_users.clone());
        let identity = tokio::select! {
            biased;
            _ = &mut *stop => return Attempt::Stopped,
            identity = client.get_me() => match identity {
                Ok(identity) => identity,
                Err(error) => return poll_failure(error, false),
            },
        };
        let channel = Arc::new(Telegram { client, identity });
        debug_assert_eq!(channel.name(), TELEGRAM);
        if self.host == Host::Desktop {
            let _policy_guard = self.slot.policy_lock.lock().await;
            let policy = {
                let mut info = self.slot.inner.lock().unwrap();
                info.lease_held = true;
                TelegramPolicy::from_setup(info.config.as_ref())
            };
            self.app.apply_telegram_policy(policy).await;
        }
        self.slot.connected(&channel, holder);
        if channel.client.has_allowed_users() {
            self.app.hub.resume_prefix("telegram:");
            if let Err(error) = self
                .app
                .hub
                .resume_telegram(&self.app, &channel.client)
                .await
            {
                tracing::error!(%error, "Could not resume Telegram conversation work");
            }
        } else {
            self.app.hub.cancel_prefix(&self.app, "telegram:").await;
        }
        self.app.live.reconcile().await;

        let (poll_stop, stopped) = oneshot::channel();
        let mut poll = {
            let channel = channel.clone();
            let app = self.app.clone();
            let slot = self.slot.clone();
            let observe: Observer = Box::new({
                let channel = channel.clone();
                let live = app.live.clone();
                move |status| {
                    let changed = slot.observe(&channel, holder, status);
                    let live = live.clone();
                    Box::pin(async move {
                        if changed {
                            live.reconcile().await;
                        }
                    })
                }
            });
            tokio::spawn(async move { channel.run(app, holder.host, observe, stopped).await })
        };
        let (stop_reason, outcome) = tokio::select! {
            biased;
            reason = &mut *stop => (Some(reason.unwrap_or(StopReason::Shutdown)), None),
            result = &mut poll => (None, Some(result)),
        };
        let save_pending = stop_reason == Some(StopReason::Shutdown);
        if save_pending {
            self.app.hub.prepare_telegram_shutdown(&self.app);
        } else {
            self.app.hub.disconnect_prefix(&self.app, "telegram:");
        }
        let healthy = self.slot.unmount(&channel, holder);
        let stop_poll = async {
            if stop_reason.is_some() {
                let _ = poll_stop.send(());
                let _ = poll.await;
            }
        };
        let ((), ()) = tokio::join!(stop_poll, channel.client.close_prompts());
        let drain = self.app.hub.drain_prefix(
            &self.app,
            "telegram:",
            Duration::from_secs(10),
            save_pending,
        );
        let ((), persisted) = tokio::join!(self.app.live.reconcile(), drain);
        if let Err(error) = persisted {
            tracing::error!(%error, "Could not save pending Telegram conversation work");
        }
        if self.host == Host::Desktop {
            let _policy_guard = self.slot.policy_lock.lock().await;
            self.slot.inner.lock().unwrap().lease_held = false;
            self.app
                .apply_telegram_policy(TelegramPolicy::default())
                .await;
        }
        self.app.live.reconcile().await;
        match outcome {
            None => Attempt::Stopped,
            Some(Ok(Err(error))) => poll_failure(error, healthy),
            Some(Ok(Ok(())) | Err(_)) => Attempt::Retry("Telegram 轮询意外停止。".into(), healthy),
        }
    }
}

fn poll_failure(error: PollError, healthy: bool) -> Attempt {
    match error {
        PollError::Conflict => Attempt::Conflict,
        PollError::Api(404) => Attempt::Failed(PollError::Unauthorized.to_string()),
        PollError::Unauthorized | PollError::Webhook | PollError::InvalidIdentity => {
            Attempt::Failed(error.to_string())
        }
        _ => Attempt::Retry(error.to_string(), healthy),
    }
}

fn external_message(holder: Option<Holder>) -> String {
    match holder {
        Some(Holder {
            pid,
            host: Host::Desktop,
            ..
        }) => format!(
            "Telegram 已由 Cortana 桌面应用运行（PID {pid}）。在桌面应用的「通道」页停用 Telegram，或退出桌面应用后再运行。"
        ),
        Some(Holder {
            pid,
            host: Host::Cli,
            ..
        }) => format!(
            "另一个 cortana telegram 进程（PID {pid}）正在运行；外部托管期间不会与桌面自动续接对话，退出该进程后再运行或由桌面自动接管。"
        ),
        Some(Holder {
            pid,
            host: Host::Legacy,
            ..
        }) => format!(
            "旧版 cortana telegram 进程（PID {pid}）正在运行；外部托管期间不会与桌面自动续接对话，退出旧进程后再运行。"
        ),
        None => "Telegram 租约已被另一进程持有，请在该进程退出后重试。".into(),
    }
}
