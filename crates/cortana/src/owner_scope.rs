//! Owner identity binding and cross-channel routing scope resolution.

use std::sync::{
    RwLock,
    atomic::{AtomicBool, Ordering},
};

use cortana_core::{BoxError, TapeStore};
use cortana_topic::{OwnerBinding, TopicInfo, Topics};
use tokio::sync::{Mutex as AsyncMutex, watch};

use crate::{CLI_TAPE, channels::chat_id, config::TelegramSetup, desktop::DESKTOP_TAPE};

/// Shared logical topic routing space for the local Desktop and sole bound Telegram owner.
pub(crate) const OWNER_SPACE: &str = "owner";

/// Ledger tape backing [`OWNER_SPACE`].
pub(crate) const OWNER_LEDGER: &str = "owner~topics";

/// Non-routable destination sentinel returned when a task targets a Telegram channel that
/// is no longer authorized to share [`OWNER_SPACE`].
pub(crate) const BLOCKED_OWNER_DESTINATION: &str = "owner:blocked";

/// Runtime Telegram configuration relevant to single-owner cross-channel sharing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct TelegramPolicy {
    /// Whether Telegram hosting is currently enabled.
    pub enabled: bool,
    /// Present only when Telegram's allowlist contains exactly one positive user ID.
    pub sole_allowed_user: Option<i64>,
}

impl TelegramPolicy {
    /// Build policy from resolved Telegram config.
    pub(crate) fn from_setup(setup: Option<&TelegramSetup>) -> Self {
        let Some(setup) = setup else {
            return Self::default();
        };
        if !setup.enabled {
            return Self::default();
        }
        let sole_allowed_user = (setup.allowed_users.len() == 1)
            .then(|| *setup.allowed_users.iter().next().expect("single user"))
            .filter(|&uid| uid > 0);
        Self {
            enabled: true,
            sole_allowed_user,
        }
    }

    /// Whether Telegram is currently configured for a single private owner.
    pub(crate) fn single_owner(&self) -> Option<i64> {
        self.enabled.then_some(self.sole_allowed_user).flatten()
    }
}

/// Resolved physical channel, logical topic space, and authorization scope for one interaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RoutingScope {
    /// Physical channel identifier (`"desktop"`, `"telegram:<chat_id>"`, `"cli"`).
    pub channel: String,
    /// Logical topic routing space (`"owner"` or isolated `channel`).
    pub space: String,
    /// Authorization scope for temporary in-memory topic grants.
    pub auth_scope: String,
    /// Whether Desktop and the bound sole Telegram private DM are actively sharing `"owner"`.
    pub shared: bool,
}

/// Coordinates owner identity binding, lazy legacy ledger migration, and policy transitions.
pub(crate) struct OwnerScope {
    policy: RwLock<TelegramPolicy>,
    policy_tx: watch::Sender<u64>,
    bound_cache: RwLock<Option<i64>>,
    warmed: AtomicBool,
    import_lock: AsyncMutex<()>,
}

impl OwnerScope {
    /// Create a scope coordinator with the initial Telegram policy.
    pub(crate) fn new(policy: TelegramPolicy) -> Self {
        let (policy_tx, _) = watch::channel(0);
        Self {
            policy: RwLock::new(policy),
            policy_tx,
            bound_cache: RwLock::new(None),
            warmed: AtomicBool::new(false),
            import_lock: AsyncMutex::new(()),
        }
    }

    /// Subscribe to Telegram policy generation updates.
    pub(crate) fn subscribe_policy(&self) -> watch::Receiver<u64> {
        self.policy_tx.subscribe()
    }

    /// Populate the cached persisted owner Telegram ID from the ledger once so synchronous
    /// authorization scopes (`sync_auth_scope`) stay stable from startup even when Telegram is
    /// disabled or externally leased (`Phase::External`).
    pub(crate) async fn warm(&self, topics: &Topics) {
        if self.warmed.load(Ordering::Acquire) {
            return;
        }
        if self.bound_telegram_id(topics).await.is_ok() {
            self.warmed.store(true, Ordering::Release);
        }
    }

    /// Current Telegram policy snapshot.
    pub(crate) fn policy(&self) -> TelegramPolicy {
        self.policy.read().unwrap().clone()
    }

    /// Update Telegram policy and return `true` if it changed.
    pub(crate) fn set_policy(&self, policy: TelegramPolicy) -> bool {
        let mut guard = self.policy.write().unwrap();
        if *guard == policy {
            return false;
        }
        *guard = policy;
        drop(guard);
        self.policy_tx
            .send_modify(|version| *version = version.wrapping_add(1));
        true
    }

    /// Check whether the persisted shared owner ledger already exists.
    pub(crate) async fn has_owner_ledger(&self, store: &dyn TapeStore) -> Result<bool, BoxError> {
        Ok(!store.read(OWNER_LEDGER).await?.is_empty())
    }

    /// Read the persisted owner Telegram ID from the shared ledger without mutating it.
    pub(crate) async fn bound_telegram_id(&self, topics: &Topics) -> Result<Option<i64>, BoxError> {
        let bound = topics.owner_binding(OWNER_SPACE).await?;
        if bound.is_some() {
            *self.bound_cache.write().unwrap() = bound;
        }
        self.warmed.store(true, Ordering::Release);
        Ok(bound)
    }

    /// Synchronously check whether `uid` is currently authorized to share [`OWNER_SPACE`] using
    /// the cached owner binding.
    pub(crate) fn can_share_telegram_sync(&self, uid: i64) -> bool {
        uid > 0
            && self.policy().single_owner() == Some(uid)
            && *self.bound_cache.read().unwrap() == Some(uid)
    }

    /// Check whether `uid` is currently authorized to share [`OWNER_SPACE`], without mutating the ledger.
    pub(crate) async fn can_share_telegram(
        &self,
        topics: &Topics,
        uid: i64,
    ) -> Result<bool, BoxError> {
        if uid <= 0 || self.policy().single_owner() != Some(uid) {
            return Ok(false);
        }
        let bound = self.bound_telegram_id(topics).await?;
        Ok(bound == Some(uid) && self.policy().single_owner() == Some(uid))
    }

    /// Resolve routing scope for the local Desktop channel.
    ///
    /// When the shared owner space is active (either already persisted or currently enabled
    /// with a single allowed Telegram owner), Desktop uses [`OWNER_SPACE`] and lazily imports
    /// legacy single-channel ledgers atomically without modifying original user tapes.
    pub(crate) async fn resolve_desktop(
        &self,
        topics: &Topics,
        store: &dyn TapeStore,
    ) -> Result<RoutingScope, BoxError> {
        let policy = self.policy();
        let has_ledger = self.has_owner_ledger(store).await?;
        let single_owner = policy.single_owner();
        if !has_ledger && single_owner.is_none() {
            return Ok(RoutingScope {
                channel: DESKTOP_TAPE.into(),
                space: DESKTOP_TAPE.into(),
                auth_scope: DESKTOP_TAPE.into(),
                shared: false,
            });
        }
        let _import = self.import_lock.lock().await;
        if let Some(uid) = single_owner {
            match topics.ensure_owner_binding(OWNER_SPACE, uid).await? {
                OwnerBinding::Matched(bound) => {
                    *self.bound_cache.write().unwrap() = Some(bound);
                    self.warmed.store(true, Ordering::Release);
                    let tg_channel = format!("telegram:{uid}");
                    topics
                        .import_legacy_ledger(OWNER_SPACE, DESKTOP_TAPE, Some(uid))
                        .await?;
                    topics
                        .import_legacy_ledger(OWNER_SPACE, &tg_channel, Some(uid))
                        .await?;
                    return Ok(RoutingScope {
                        channel: DESKTOP_TAPE.into(),
                        space: OWNER_SPACE.into(),
                        auth_scope: format!("owner:tg:{uid}"),
                        shared: true,
                    });
                }
                OwnerBinding::Conflict { bound } => {
                    *self.bound_cache.write().unwrap() = Some(bound);
                    self.warmed.store(true, Ordering::Release);
                    topics
                        .import_legacy_ledger(OWNER_SPACE, DESKTOP_TAPE, None)
                        .await?;
                    return Ok(RoutingScope {
                        channel: DESKTOP_TAPE.into(),
                        space: OWNER_SPACE.into(),
                        auth_scope: "owner:desktop".into(),
                        shared: false,
                    });
                }
                OwnerBinding::Unbound => unreachable!("ensure_owner_binding binds or conflicts"),
            }
        }
        let _ = self.bound_telegram_id(topics).await?;
        topics
            .import_legacy_ledger(OWNER_SPACE, DESKTOP_TAPE, None)
            .await?;
        Ok(RoutingScope {
            channel: DESKTOP_TAPE.into(),
            space: OWNER_SPACE.into(),
            auth_scope: "owner:desktop".into(),
            shared: false,
        })
    }

    /// Resolve routing scope for an incoming Telegram message.
    ///
    /// Shares [`OWNER_SPACE`] only when the chat is a 1:1 private DM (`is_private && chat_id > 0
    /// && chat_id == sender_user_id`), Telegram is enabled with `chat_id` as the sole allowed user,
    /// and the persisted owner binding either matches `chat_id` or is newly claimed by `chat_id`.
    /// All other Telegram chats (groups, multi-user allowlists, disabled Telegram, or conflicting
    /// sole user IDs) are strictly isolated to their own `telegram:<chat_id>` space.
    pub(crate) async fn resolve_telegram(
        &self,
        topics: &Topics,
        chat_id: i64,
        sender_user_id: i64,
        is_private: bool,
    ) -> Result<RoutingScope, BoxError> {
        let channel = format!("telegram:{chat_id}");
        let policy = self.policy();
        let eligible = is_private
            && chat_id > 0
            && chat_id == sender_user_id
            && policy.single_owner() == Some(chat_id);
        if !eligible {
            let space = self.isolated_telegram_space(topics, &channel).await?;
            return Ok(RoutingScope {
                channel: channel.clone(),
                space,
                auth_scope: channel,
                shared: false,
            });
        }
        let _import = self.import_lock.lock().await;
        if self.policy().single_owner() != Some(chat_id) {
            return self.resolve_isolated_telegram(topics, &channel).await;
        }
        match topics.ensure_owner_binding(OWNER_SPACE, chat_id).await? {
            OwnerBinding::Matched(bound) => {
                *self.bound_cache.write().unwrap() = Some(bound);
                self.warmed.store(true, Ordering::Release);
                if self.policy().single_owner() != Some(chat_id) {
                    return self.resolve_isolated_telegram(topics, &channel).await;
                }
                topics
                    .import_legacy_ledger(OWNER_SPACE, DESKTOP_TAPE, Some(chat_id))
                    .await?;
                topics
                    .import_legacy_ledger(OWNER_SPACE, &channel, Some(chat_id))
                    .await?;
                if self.policy().single_owner() != Some(chat_id) {
                    return self.resolve_isolated_telegram(topics, &channel).await;
                }
                Ok(RoutingScope {
                    channel,
                    space: OWNER_SPACE.into(),
                    auth_scope: format!("owner:tg:{chat_id}"),
                    shared: true,
                })
            }
            OwnerBinding::Conflict { bound } => {
                *self.bound_cache.write().unwrap() = Some(bound);
                self.warmed.store(true, Ordering::Release);
                self.resolve_isolated_telegram(topics, &channel).await
            }
            OwnerBinding::Unbound => unreachable!("ensure_owner_binding binds or conflicts"),
        }
    }

    /// Resolve a strictly isolated scope for a Telegram channel that must not access [`OWNER_SPACE`].
    pub(crate) async fn resolve_isolated_telegram(
        &self,
        topics: &Topics,
        channel: &str,
    ) -> Result<RoutingScope, BoxError> {
        let space = self.isolated_telegram_space(topics, channel).await?;
        Ok(RoutingScope {
            channel: channel.to_owned(),
            space,
            auth_scope: channel.to_owned(),
            shared: false,
        })
    }

    async fn isolated_telegram_space(
        &self,
        topics: &Topics,
        channel: &str,
    ) -> Result<String, BoxError> {
        if topics.has_imported_source(OWNER_SPACE, channel).await? {
            Ok(format!("{channel}~isolated"))
        } else {
            Ok(channel.to_owned())
        }
    }

    /// Resolve routing scope for the local CLI chat command (always isolated).
    pub(crate) fn resolve_cli(&self) -> RoutingScope {
        RoutingScope {
            channel: CLI_TAPE.into(),
            space: CLI_TAPE.into(),
            auth_scope: CLI_TAPE.into(),
            shared: false,
        }
    }

    /// Resolve the current scope for a known physical channel name without side effects when isolated.
    pub(crate) async fn resolve_channel(
        &self,
        topics: &Topics,
        store: &dyn TapeStore,
        channel: &str,
    ) -> Result<RoutingScope, BoxError> {
        match channel {
            DESKTOP_TAPE => self.resolve_desktop(topics, store).await,
            CLI_TAPE => Ok(self.resolve_cli()),
            _ => {
                if let Some(id) = chat_id(channel)
                    && id > 0
                {
                    return self.resolve_telegram(topics, id, id, true).await;
                }
                Ok(RoutingScope {
                    channel: channel.to_owned(),
                    space: channel.to_owned(),
                    auth_scope: channel.to_owned(),
                    shared: false,
                })
            }
        }
    }

    /// Resolve the logical space for a known channel without mutating or migrating ledgers.
    pub(crate) async fn lookup_space_readonly(
        &self,
        topics: &Topics,
        store: &dyn TapeStore,
        channel: &str,
    ) -> Result<String, BoxError> {
        match channel {
            DESKTOP_TAPE => {
                if self.has_owner_ledger(store).await? {
                    Ok(OWNER_SPACE.into())
                } else {
                    Ok(DESKTOP_TAPE.into())
                }
            }
            CLI_TAPE => Ok(CLI_TAPE.into()),
            _ => {
                if let Some(uid) = chat_id(channel)
                    && self.can_share_telegram(topics, uid).await?
                {
                    Ok(OWNER_SPACE.into())
                } else if channel.starts_with("telegram:") {
                    self.isolated_telegram_space(topics, channel).await
                } else {
                    Ok(channel.to_owned())
                }
            }
        }
    }

    /// Resolve the authoritative `(space, topic)` for a thread tape and physical channel without
    /// mutating ledgers.
    ///
    /// Always checks [`OWNER_SPACE`] first so migrated legacy tapes (`desktop`, `telegram:{uid}*`)
    /// stay bound to `OWNER_SPACE` and fail closed ([`TapeTopic::Forbidden`]) when a Telegram
    /// channel is no longer authorized to share `OWNER_SPACE`.
    pub(crate) async fn resolve_tape_topic(
        &self,
        topics: &Topics,
        channel: &str,
        thread_tape: &str,
    ) -> Result<TapeTopic, BoxError> {
        let allow_owner = if channel == DESKTOP_TAPE {
            true
        } else if let Some(uid) = chat_id(channel) {
            self.can_share_telegram(topics, uid).await?
        } else {
            false
        };
        if let Some(topic) = topics
            .find_by_tape_readonly(OWNER_SPACE, thread_tape)
            .await?
        {
            let still_allowed = allow_owner
                && (channel == DESKTOP_TAPE
                    || chat_id(channel).is_some_and(|uid| self.can_share_telegram_sync(uid)));
            return Ok(if still_allowed {
                TapeTopic::Found {
                    space: OWNER_SPACE.into(),
                    topic,
                }
            } else {
                TapeTopic::Forbidden
            });
        }
        if thread_tape == OWNER_SPACE || thread_tape.starts_with(&format!("{OWNER_SPACE}~")) {
            let still_allowed = allow_owner
                && (channel == DESKTOP_TAPE
                    || chat_id(channel).is_some_and(|uid| self.can_share_telegram_sync(uid)));
            return Ok(if still_allowed {
                TapeTopic::NotFound
            } else {
                TapeTopic::Forbidden
            });
        }
        let isolated = if channel.starts_with("telegram:") {
            self.isolated_telegram_space(topics, channel).await?
        } else {
            channel.to_owned()
        };
        if isolated != channel
            && let Some(topic) = topics.find_by_tape_readonly(&isolated, thread_tape).await?
        {
            return Ok(TapeTopic::Found {
                space: isolated,
                topic,
            });
        }
        if let Some(topic) = topics.find_by_tape_readonly(channel, thread_tape).await? {
            return Ok(TapeTopic::Found {
                space: channel.to_owned(),
                topic,
            });
        }
        Ok(TapeTopic::NotFound)
    }

    /// Synchronously compute the current authorization scope for a channel (used in grant checks).
    pub(crate) fn sync_auth_scope(&self, channel: &str) -> String {
        if channel == CLI_TAPE {
            return CLI_TAPE.into();
        }
        let policy = self.policy();
        let bound = *self.bound_cache.read().unwrap();
        if let (Some(uid), Some(bound_uid)) = (policy.single_owner(), bound)
            && uid == bound_uid
            && (channel == DESKTOP_TAPE || chat_id(channel) == Some(uid))
        {
            return format!("owner:tg:{uid}");
        }
        if channel == DESKTOP_TAPE && bound.is_some() {
            return "owner:desktop".into();
        }
        channel.to_owned()
    }

    /// Resolve the current physical delivery channel for a background task on `(origin, thread)`.
    ///
    /// For threads in [`OWNER_SPACE`], follows `topic.last_owner_channel` (updated only by
    /// relevant owner messages on that specific topic, never by unrelated chats). When a target
    /// Telegram channel is still authorized, returns it even if temporarily offline so delivery
    /// parks and retries instead of silently falling back. When a target Telegram channel is no
    /// longer authorized to share `OWNER_SPACE`, returns [`BLOCKED_OWNER_DESTINATION`].
    pub(crate) async fn resolve_task_destination(
        &self,
        topics: &Topics,
        origin: &str,
        thread: &str,
    ) -> Result<String, BoxError> {
        let origin_is_owner_candidate = if origin == DESKTOP_TAPE {
            true
        } else if let Some(uid) = chat_id(origin) {
            uid > 0 && self.bound_telegram_id(topics).await? == Some(uid)
        } else {
            false
        };
        if !origin_is_owner_candidate {
            return Ok(origin.to_owned());
        }
        let Some(topic) = topics.find_by_tape_readonly(OWNER_SPACE, thread).await? else {
            return Ok(origin.to_owned());
        };
        let target = topic.last_owner_channel.as_deref().unwrap_or(origin);
        if target == DESKTOP_TAPE {
            return Ok(DESKTOP_TAPE.to_owned());
        }
        if let Some(uid) = chat_id(target) {
            if self.can_share_telegram(topics, uid).await? {
                return Ok(target.to_owned());
            }
            return Ok(BLOCKED_OWNER_DESTINATION.to_owned());
        }
        Ok(origin.to_owned())
    }

    /// Conservative fallback destination when `resolve_task_destination` encounters a storage error.
    ///
    /// Fails closed to [`BLOCKED_OWNER_DESTINATION`] for Telegram origins targeting [`OWNER_SPACE`]
    /// threads so storage faults never silently bypass owner-space authorization.
    pub(crate) fn fallback_task_destination(origin: &str, thread: &str) -> String {
        if origin.starts_with("telegram:")
            && (thread == OWNER_SPACE || thread.starts_with(&format!("{OWNER_SPACE}~")))
        {
            BLOCKED_OWNER_DESTINATION.to_owned()
        } else {
            origin.to_owned()
        }
    }
}

/// Resolution result for looking up which authoritative space owns a thread tape.
#[derive(Debug)]
pub(crate) enum TapeTopic {
    /// The tape belongs to `space` and `channel` is authorized to access it.
    Found { space: String, topic: TopicInfo },
    /// The tape belongs to [`OWNER_SPACE`] and `channel` is NOT authorized to access it.
    Forbidden,
    /// The tape is not registered in any matching ledger.
    NotFound,
}
