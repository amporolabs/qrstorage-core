use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use async_trait::async_trait;
use axum::extract::ws::WebSocket;
use bytes::Bytes;
use http::{header, HeaderMap};
use tokio::sync::RwLock;

use crate::error::CoreError;
use crate::ids::{
    mint_entity_id, mint_invite_token, mint_qr_token, mint_staggered_qr_tokens, now_epoch_ms,
    qr_token_to_short_label, EntityId16, InviteToken, QrToken6, UserId,
};
use crate::traits::{
    AuthProvider, CloudPrintBridge, CreateOutcome, EntitlementProvider, InventoryStore, MediaFetch,
    MediaStore, VisionAiProvider, WorkspaceInviteStore,
};
use crate::types::{
    AccountExportData, AiSuggestion, AuthIdentity, AuthMethod, AuthTokenPair, BillingProvider,
    BridgePairedReceipt, BridgeWsQuery, ClaimStickerCmd, ClaimStickerResult, Container,
    CreateContainerCmd, CreateObjectCmd, CreateTagCmd, DeleteReceipt, ItemObject, LabelTarget,
    PlanTier, PrintDispatchCmd, PrintReceipt, QrLookupResult, QrSticker, ReplaceContainerCmd,
    ReplaceObjectCmd, ReplaceTagCmd, StickerStatus, SyncPage, Tag, TagPromptItem, TargetType,
    UserProfile, WorkspaceExportBundle, WorkspaceInvite, WorkspaceLimits, WorkspaceRole,
    WorkspaceSummary,
};

#[derive(Debug, Clone)]
struct StoredUserCreds {
    identity: AuthIdentity,
    password: Option<String>,
}

/// In-memory `AuthProvider` supporting password + static token + Google ID token test flows.
pub struct InMemoryAuthProvider {
    methods: Vec<AuthMethod>,
    users_by_email: RwLock<HashMap<String, StoredUserCreds>>,
    tokens: RwLock<HashMap<String, AuthIdentity>>,
    refresh_tokens: RwLock<HashMap<String, AuthIdentity>>,
}

impl Default for InMemoryAuthProvider {
    fn default() -> Self {
        Self::new(vec![AuthMethod::Password, AuthMethod::Google])
    }
}

impl InMemoryAuthProvider {
    pub fn new(methods: Vec<AuthMethod>) -> Self {
        Self {
            methods,
            users_by_email: RwLock::new(HashMap::new()),
            tokens: RwLock::new(HashMap::new()),
            refresh_tokens: RwLock::new(HashMap::new()),
        }
    }

    pub async fn seed_token(&self, token: impl Into<String>, identity: AuthIdentity) {
        self.tokens.write().await.insert(token.into(), identity);
    }

    async fn mint_pair(&self, identity: AuthIdentity) -> AuthTokenPair {
        let access = format!("tok_{}", mint_entity_id(now_epoch_ms()));
        let refresh = format!("ref_{}", mint_entity_id(now_epoch_ms()));
        self.tokens
            .write()
            .await
            .insert(access.clone(), identity.clone());
        self.refresh_tokens
            .write()
            .await
            .insert(refresh.clone(), identity.clone());
        AuthTokenPair {
            access_token: access,
            refresh_token: Some(refresh),
            expires_at: Some(now_epoch_ms() + 3_600_000),
            identity,
        }
    }
}

#[async_trait]
impl AuthProvider for InMemoryAuthProvider {
    fn supported_methods(&self) -> Vec<AuthMethod> {
        self.methods.clone()
    }

    async fn authenticate(&self, headers: &HeaderMap) -> Result<AuthIdentity, CoreError> {
        let raw = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| CoreError::unauthenticated("Missing Authorization header"))?;
        let token = raw
            .strip_prefix("Bearer ")
            .or_else(|| raw.strip_prefix("bearer "))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| CoreError::unauthenticated("Invalid Bearer token format"))?;
        self.tokens
            .read()
            .await
            .get(token)
            .cloned()
            .ok_or_else(|| CoreError::unauthenticated("Invalid or expired access token"))
    }

    async fn register_password(
        &self,
        email: &str,
        password: &str,
        display_name: Option<&str>,
    ) -> Result<AuthTokenPair, CoreError> {
        if !self.methods.contains(&AuthMethod::Password) {
            return Err(CoreError::NotFound);
        }
        let key = email.to_lowercase();
        let mut users = self.users_by_email.write().await;
        if users.contains_key(&key) {
            return Err(CoreError::conflict("Email already registered"));
        }
        let uid = UserId::new(format!("uid_{}", mint_entity_id(now_epoch_ms())))?;
        let identity = AuthIdentity {
            uid,
            email: Some(key.clone()),
            display_name: display_name.map(str::to_string),
        };
        users.insert(
            key,
            StoredUserCreds {
                identity: identity.clone(),
                password: Some(password.to_string()),
            },
        );
        drop(users);
        Ok(self.mint_pair(identity).await)
    }

    async fn login_password(&self, email: &str, password: &str) -> Result<AuthTokenPair, CoreError> {
        if !self.methods.contains(&AuthMethod::Password) {
            return Err(CoreError::NotFound);
        }
        let key = email.to_lowercase();
        let identity = {
            let users = self.users_by_email.read().await;
            let creds = users
                .get(&key)
                .ok_or_else(|| CoreError::unauthenticated("Invalid email or password"))?;
            if creds.password.as_deref() != Some(password) {
                return Err(CoreError::unauthenticated("Invalid email or password"));
            }
            creds.identity.clone()
        };
        Ok(self.mint_pair(identity).await)
    }

    async fn login_google(&self, google_id_token: &str) -> Result<AuthTokenPair, CoreError> {
        if !self.methods.contains(&AuthMethod::Google) {
            return Err(CoreError::NotFound);
        }
        if !google_id_token.starts_with("valid_google_") {
            return Err(CoreError::unauthenticated("Invalid Google ID token"));
        }
        let sub = google_id_token.trim_start_matches("valid_google_");
        let uid = UserId::new(format!("google_{}", sub))?;
        let identity = AuthIdentity {
            uid,
            email: Some(format!("{}@gmail.example", sub)),
            display_name: Some(format!("Google User {}", sub)),
        };
        Ok(self.mint_pair(identity).await)
    }

    async fn refresh_session(&self, refresh_token: &str) -> Result<AuthTokenPair, CoreError> {
        let identity = self
            .refresh_tokens
            .read()
            .await
            .get(refresh_token)
            .cloned()
            .ok_or_else(|| CoreError::unauthenticated("Invalid refresh token"))?;
        Ok(self.mint_pair(identity).await)
    }

    async fn logout(&self, _uid: &UserId, refresh_token: Option<&str>) -> Result<(), CoreError> {
        if let Some(rt) = refresh_token {
            self.refresh_tokens.write().await.remove(rt);
        }
        Ok(())
    }

    async fn delete_auth_user(&self, uid: &UserId) -> Result<(), CoreError> {
        self.users_by_email
            .write()
            .await
            .retain(|_, v| &v.identity.uid != uid);
        self.tokens.write().await.retain(|_, v| &v.uid != uid);
        self.refresh_tokens
            .write()
            .await
            .retain(|_, v| &v.uid != uid);
        Ok(())
    }
}

#[derive(Debug, Clone)]
struct WsRecord {
    id: EntityId16,
    name: String,
    owner_uid: UserId,
    plan: PlanTier,
    billing_provider: BillingProvider,
    item_limit: Option<u32>,
    bonus_slots: u32,
    member_limit: u32,
    ai_used_month: u32,
    ai_limit_month: u32,
    roles: HashMap<UserId, WorkspaceRole>,
    item_count: u32,
    updated_at: u64,
}

impl WsRecord {
    fn to_summary(&self, caller_uid: &UserId) -> WorkspaceSummary {
        WorkspaceSummary {
            id: self.id.clone(),
            name: self.name.clone(),
            role: self
                .roles
                .get(caller_uid)
                .copied()
                .unwrap_or(WorkspaceRole::Viewer),
            plan: self.plan,
            billing_provider: self.billing_provider,
            current_period_end: None,
            cancel_at_period_end: false,
            item_count: self.item_count,
            item_limit: self.item_limit,
            bonus_slots: self.bonus_slots,
            member_count: self.roles.len() as u32,
            member_limit: self.member_limit,
            ai_used_month: self.ai_used_month,
            ai_limit_month: self.ai_limit_month,
            updated_at: self.updated_at,
        }
    }
}

#[derive(Default)]
struct StoreState {
    last_ts: u64,
    users: HashMap<UserId, UserProfile>,
    workspaces: HashMap<EntityId16, WsRecord>,
    containers: HashMap<EntityId16, Container>,
    objects: HashMap<EntityId16, ItemObject>,
    tags: HashMap<EntityId16, Tag>,
    stickers: HashMap<QrToken6, QrSticker>,
    invites: HashMap<InviteToken, InviteRecord>,
}

#[derive(Clone)]
struct InviteRecord {
    invite: WorkspaceInvite,
    used_count: u16,
}

impl StoreState {
    fn next_ts(&mut self) -> u64 {
        let now = now_epoch_ms();
        let next = now.max(self.last_ts + 1);
        self.last_ts = next;
        next
    }

    fn container_has_cycle(
        &self,
        ws_id: &EntityId16,
        id: &EntityId16,
        proposed_parent: Option<&EntityId16>,
    ) -> Result<(), CoreError> {
        let Some(mut cur) = proposed_parent.cloned() else {
            return Ok(());
        };
        let mut hops = 0;
        while hops < 512 {
            if &cur == id {
                return Err(CoreError::validation("Container hierarchy cycle detected"));
            }
            let c = self
                .containers
                .get(&cur)
                .filter(|c| &c.workspace_id == ws_id && c.deleted_at.is_none())
                .ok_or_else(|| {
                    CoreError::validation("Parent container not found in workspace")
                })?;
            match &c.parent_container_id {
                Some(next) => {
                    cur = next.clone();
                    hops += 1;
                }
                None => return Ok(()),
            }
        }
        Err(CoreError::validation("Container hierarchy depth exceeded"))
    }

    fn tag_has_cycle(
        &self,
        ws_id: &EntityId16,
        id: &EntityId16,
        proposed_parent: Option<&EntityId16>,
    ) -> Result<(), CoreError> {
        let Some(mut cur) = proposed_parent.cloned() else {
            return Ok(());
        };
        let mut hops = 0;
        while hops < 512 {
            if &cur == id {
                return Err(CoreError::validation("Tag hierarchy cycle detected"));
            }
            let t = self
                .tags
                .get(&cur)
                .filter(|t| &t.workspace_id == ws_id && t.deleted_at.is_none())
                .ok_or_else(|| CoreError::validation("Parent tag not found in workspace"))?;
            match &t.parent_tag_id {
                Some(next) => {
                    cur = next.clone();
                    hops += 1;
                }
                None => return Ok(()),
            }
        }
        Err(CoreError::validation("Tag hierarchy depth exceeded"))
    }

    fn mint_unique_qr_token(&self) -> QrToken6 {
        loop {
            let tok = mint_qr_token();
            if !self.stickers.contains_key(&tok) {
                return tok;
            }
        }
    }
}

/// Thread-safe in-memory `InventoryStore` + `EntitlementProvider` + `WorkspaceInviteStore`.
pub struct InMemoryInventoryStore {
    state: Arc<RwLock<StoreState>>,
    default_plan: PlanTier,
    in_app_billing: bool,
}

impl Default for InMemoryInventoryStore {
    fn default() -> Self {
        Self::new(PlanTier::Free, true)
    }
}

impl InMemoryInventoryStore {
    pub fn new(default_plan: PlanTier, in_app_billing: bool) -> Self {
        Self {
            state: Arc::new(RwLock::new(StoreState::default())),
            default_plan,
            in_app_billing,
        }
    }

    pub async fn set_workspace_plan(&self, ws_id: &EntityId16, plan: PlanTier) {
        let mut st = self.state.write().await;
        if let Some(ws) = st.workspaces.get_mut(ws_id) {
            ws.plan = plan;
            let (il, ml, ai) = plan_defaults(plan);
            ws.item_limit = il;
            ws.member_limit = ml;
            ws.ai_limit_month = ai;
        }
    }

    pub async fn add_member(&self, ws_id: &EntityId16, uid: UserId, role: WorkspaceRole) {
        let mut st = self.state.write().await;
        if let Some(ws) = st.workspaces.get_mut(ws_id) {
            ws.roles.insert(uid, role);
        }
    }
}

fn plan_defaults(plan: PlanTier) -> (Option<u32>, u32, u32) {
    match plan {
        PlanTier::Selfhosted => (None, 1, 0),
        PlanTier::Free => (Some(100), 1, 50),
        PlanTier::Pro => (Some(2500), 5, 300),
        PlanTier::Team => (Some(15000), 10, 1000),
    }
}

#[async_trait]
impl InventoryStore for InMemoryInventoryStore {
    async fn ensure_user_and_default_workspace(
        &self,
        id: &AuthIdentity,
    ) -> Result<UserProfile, CoreError> {
        let mut st = self.state.write().await;
        if let Some(existing) = st.users.get(&id.uid) {
            return Ok(existing.clone());
        }
        let now = st.next_ts();
        let ws_id = mint_entity_id(now);
        let (item_limit, member_limit, ai_limit_month) = plan_defaults(self.default_plan);
        let mut roles = HashMap::new();
        roles.insert(id.uid.clone(), WorkspaceRole::Owner);

        st.workspaces.insert(
            ws_id.clone(),
            WsRecord {
                id: ws_id.clone(),
                name: "My Storage".to_string(),
                owner_uid: id.uid.clone(),
                plan: self.default_plan,
                billing_provider: BillingProvider::None,
                item_limit,
                bonus_slots: 0,
                member_limit,
                ai_used_month: 0,
                ai_limit_month,
                roles,
                item_count: 0,
                updated_at: now,
            },
        );

        let profile = UserProfile {
            uid: id.uid.clone(),
            email: id.email.clone(),
            display_name: id.display_name.clone(),
            default_workspace_id: ws_id,
            created_at: now,
        };
        st.users.insert(id.uid.clone(), profile.clone());
        Ok(profile)
    }

    async fn update_user_profile(
        &self,
        uid: &UserId,
        display_name: Option<String>,
    ) -> Result<UserProfile, CoreError> {
        let mut st = self.state.write().await;
        let user = st.users.get_mut(uid).ok_or(CoreError::NotFound)?;
        user.display_name = display_name;
        Ok(user.clone())
    }

    async fn list_user_workspaces(&self, uid: &UserId) -> Result<Vec<WorkspaceSummary>, CoreError> {
        let st = self.state.read().await;
        let mut out: Vec<WorkspaceSummary> = st
            .workspaces
            .values()
            .filter(|w| w.roles.contains_key(uid))
            .map(|w| w.to_summary(uid))
            .collect();
        out.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(out)
    }

    async fn get_member_role(
        &self,
        ws_id: &EntityId16,
        uid: &UserId,
    ) -> Result<Option<WorkspaceRole>, CoreError> {
        let st = self.state.read().await;
        Ok(st
            .workspaces
            .get(ws_id)
            .and_then(|w| w.roles.get(uid).copied()))
    }

    async fn sync_since(
        &self,
        ws_id: &EntityId16,
        since: u64,
        limit: u32,
    ) -> Result<SyncPage, CoreError> {
        let mut st = self.state.write().await;
        let ws = st.workspaces.get(ws_id).ok_or(CoreError::NotFound)?;
        let ws_summary = ws.to_summary(&ws.owner_uid);

        let filter_record = |updated_at: u64, deleted_at: Option<u64>| -> bool {
            if since == 0 {
                deleted_at.is_none()
            } else {
                updated_at > since
            }
        };

        enum SyncRecord {
            Container(Container),
            Object(ItemObject),
            Tag(Tag),
        }
        impl SyncRecord {
            fn sort_key(&self) -> (u64, u8, &str) {
                match self {
                    Self::Container(c) => (c.updated_at, 0, c.id.as_str()),
                    Self::Object(o) => (o.updated_at, 1, o.id.as_str()),
                    Self::Tag(t) => (t.updated_at, 2, t.id.as_str()),
                }
            }
        }

        let mut all_records = Vec::new();
        all_records.extend(
            st.containers
                .values()
                .filter(|c| &c.workspace_id == ws_id && filter_record(c.updated_at, c.deleted_at))
                .cloned()
                .map(SyncRecord::Container),
        );
        all_records.extend(
            st.objects
                .values()
                .filter(|o| &o.workspace_id == ws_id && filter_record(o.updated_at, o.deleted_at))
                .cloned()
                .map(SyncRecord::Object),
        );
        all_records.extend(
            st.tags
                .values()
                .filter(|t| &t.workspace_id == ws_id && filter_record(t.updated_at, t.deleted_at))
                .cloned()
                .map(SyncRecord::Tag),
        );
        all_records.sort_by(|a, b| a.sort_key().cmp(&b.sort_key()));

        let cap = limit as usize;
        let has_more = all_records.len() > cap;
        if has_more {
            all_records.truncate(cap);
        }

        let mut containers = Vec::new();
        let mut objects = Vec::new();
        let mut tags = Vec::new();
        for rec in all_records {
            match rec {
                SyncRecord::Container(c) => containers.push(c),
                SyncRecord::Object(o) => objects.push(o),
                SyncRecord::Tag(t) => tags.push(t),
            }
        }

        let max_seen = containers
            .iter()
            .map(|c| c.updated_at)
            .chain(objects.iter().map(|o| o.updated_at))
            .chain(tags.iter().map(|t| t.updated_at))
            .max()
            .unwrap_or(since);

        let server_time = now_epoch_ms().max(st.last_ts).max(max_seen);
        st.last_ts = server_time;
        let next_since = if has_more { max_seen } else { server_time };

        Ok(SyncPage {
            server_time,
            has_more,
            next_since,
            workspace: ws_summary,
            containers,
            objects,
            tags,
        })
    }

    async fn list_active_tags(&self, ws_id: &EntityId16) -> Result<Vec<Tag>, CoreError> {
        let st = self.state.read().await;
        Ok(st
            .tags
            .values()
            .filter(|t| &t.workspace_id == ws_id && t.deleted_at.is_none())
            .cloned()
            .collect())
    }

    async fn get_label_targets(
        &self,
        ws_id: &EntityId16,
        ids: &[EntityId16],
    ) -> Result<Vec<LabelTarget>, CoreError> {
        let st = self.state.read().await;
        let mut out = Vec::new();
        for id in ids {
            if let Some(c) = st
                .containers
                .get(id)
                .filter(|c| &c.workspace_id == ws_id && c.deleted_at.is_none())
            {
                out.push(LabelTarget {
                    id: c.id.clone(),
                    qr_token: c.qr_token.clone(),
                    short_code: c.short_code.clone(),
                    name: c.name.clone(),
                });
            } else if let Some(o) = st
                .objects
                .get(id)
                .filter(|o| &o.workspace_id == ws_id && o.deleted_at.is_none())
            {
                out.push(LabelTarget {
                    id: o.id.clone(),
                    qr_token: o.qr_token.clone(),
                    short_code: o.short_code.clone(),
                    name: o.name.clone(),
                });
            }
        }
        Ok(out)
    }

    async fn get_photo_rev(
        &self,
        ws_id: &EntityId16,
        item_id: &EntityId16,
    ) -> Result<Option<u32>, CoreError> {
        let st = self.state.read().await;
        if let Some(c) = st
            .containers
            .get(item_id)
            .filter(|c| &c.workspace_id == ws_id && c.deleted_at.is_none())
        {
            return Ok(Some(c.photo_rev));
        }
        if let Some(o) = st
            .objects
            .get(item_id)
            .filter(|o| &o.workspace_id == ws_id && o.deleted_at.is_none())
        {
            return Ok(Some(o.photo_rev));
        }
        Ok(None)
    }

    async fn create_container_checked(
        &self,
        ws_id: &EntityId16,
        req: CreateContainerCmd,
        item_limit: Option<u32>,
    ) -> Result<CreateOutcome<Container>, CoreError> {
        let mut st = self.state.write().await;
        if let Some(id) = &req.id {
            if let Some(existing) = st.containers.get(id) {
                if &existing.workspace_id == ws_id {
                    return Ok(CreateOutcome::AlreadyExists(existing.clone()));
                }
                return Err(CoreError::conflict("Container ID already exists"));
            }
        }

        let ws = st.workspaces.get(ws_id).ok_or(CoreError::NotFound)?;
        if let Some(limit) = item_limit {
            if ws.item_count >= limit {
                return Err(CoreError::limit_reached(
                    format!(
                        "Workspace item limit reached ({} / {}).",
                        ws.item_count, limit
                    ),
                    Some(serde_json::json!({
                        "resource": "items",
                        "current": ws.item_count,
                        "limit": limit
                    })),
                ));
            }
        }

        let now = st.next_ts();
        let id = req.id.unwrap_or_else(|| mint_entity_id(now));
        st.container_has_cycle(ws_id, &id, req.parent_container_id.as_ref())?;

        let qr_token = match req.qr_token {
            Some(t) => {
                if st.stickers.contains_key(&t) {
                    return Err(CoreError::conflict("QR token collision"));
                }
                t
            }
            None => st.mint_unique_qr_token(),
        };
        let short_code = qr_token_to_short_label(&qr_token);

        let container = Container {
            id: id.clone(),
            workspace_id: ws_id.clone(),
            qr_token: qr_token.clone(),
            short_code: short_code.clone(),
            name: req.name,
            description: req.description,
            parent_container_id: req.parent_container_id,
            photo_rev: 0,
            created_at: now,
            updated_at: now,
            deleted_at: None,
        };

        st.containers.insert(id.clone(), container.clone());
        st.stickers.insert(
            qr_token.clone(),
            QrSticker {
                qr_token,
                short_code,
                batch_id: None,
                status: StickerStatus::Claimed,
                workspace_id: Some(ws_id.clone()),
                target_type: Some(TargetType::Container),
                target_id: Some(id),
                bonus_slots_grant: 0,
                claimed_at: Some(now),
            },
        );
        let ws_mut = st.workspaces.get_mut(ws_id).expect("ws checked");
        ws_mut.item_count += 1;
        ws_mut.updated_at = now;

        Ok(CreateOutcome::Created(container))
    }

    async fn replace_container(
        &self,
        ws_id: &EntityId16,
        id: &EntityId16,
        cmd: ReplaceContainerCmd,
    ) -> Result<Container, CoreError> {
        let mut st = self.state.write().await;
        st.container_has_cycle(ws_id, id, cmd.parent_container_id.as_ref())?;
        let now = st.next_ts();
        let c = st
            .containers
            .get_mut(id)
            .filter(|c| &c.workspace_id == ws_id && c.deleted_at.is_none())
            .ok_or(CoreError::NotFound)?;
        c.name = cmd.name;
        c.description = cmd.description;
        c.parent_container_id = cmd.parent_container_id;
        c.updated_at = now;
        Ok(c.clone())
    }

    async fn soft_delete_container(
        &self,
        ws_id: &EntityId16,
        id: &EntityId16,
    ) -> Result<DeleteReceipt, CoreError> {
        let mut st = self.state.write().await;
        let existing = st
            .containers
            .get(id)
            .filter(|c| &c.workspace_id == ws_id)
            .ok_or(CoreError::NotFound)?
            .clone();

        if let Some(deleted_at) = existing.deleted_at {
            return Ok(DeleteReceipt {
                id: id.clone(),
                deleted_at,
            });
        }

        let now = st.next_ts();
        let reparent_to = existing.parent_container_id.clone();

        if let Some(c) = st.containers.get_mut(id) {
            c.deleted_at = Some(now);
            c.updated_at = now;
        }
        for c in st.containers.values_mut() {
            if &c.workspace_id == ws_id
                && c.deleted_at.is_none()
                && c.parent_container_id.as_ref() == Some(id)
            {
                c.parent_container_id = reparent_to.clone();
                c.updated_at = now;
            }
        }
        for o in st.objects.values_mut() {
            if &o.workspace_id == ws_id
                && o.deleted_at.is_none()
                && o.container_id.as_ref() == Some(id)
            {
                o.container_id = reparent_to.clone();
                o.updated_at = now;
            }
        }
        if let Some(ws) = st.workspaces.get_mut(ws_id) {
            ws.item_count = ws.item_count.saturating_sub(1);
            ws.updated_at = now;
        }

        Ok(DeleteReceipt {
            id: id.clone(),
            deleted_at: now,
        })
    }

    async fn create_object_checked(
        &self,
        ws_id: &EntityId16,
        req: CreateObjectCmd,
        item_limit: Option<u32>,
    ) -> Result<CreateOutcome<ItemObject>, CoreError> {
        let mut st = self.state.write().await;
        if let Some(id) = &req.id {
            if let Some(existing) = st.objects.get(id) {
                if &existing.workspace_id == ws_id {
                    return Ok(CreateOutcome::AlreadyExists(existing.clone()));
                }
                return Err(CoreError::conflict("Object ID already exists"));
            }
        }

        let ws = st.workspaces.get(ws_id).ok_or(CoreError::NotFound)?;
        if let Some(limit) = item_limit {
            if ws.item_count >= limit {
                return Err(CoreError::limit_reached(
                    format!(
                        "Workspace item limit reached ({} / {}).",
                        ws.item_count, limit
                    ),
                    Some(serde_json::json!({
                        "resource": "items",
                        "current": ws.item_count,
                        "limit": limit
                    })),
                ));
            }
        }

        if let Some(cid) = &req.container_id {
            if !st
                .containers
                .get(cid)
                .is_some_and(|c| &c.workspace_id == ws_id && c.deleted_at.is_none())
            {
                return Err(CoreError::validation("Parent container not found"));
            }
        }
        for tid in &req.tag_ids {
            if !st
                .tags
                .get(tid)
                .is_some_and(|t| &t.workspace_id == ws_id && t.deleted_at.is_none())
            {
                return Err(CoreError::validation(format!("Unknown tagId '{}'", tid)));
            }
        }

        let now = st.next_ts();
        let id = req.id.unwrap_or_else(|| mint_entity_id(now));
        let qr_token = match req.qr_token {
            Some(t) => {
                if st.stickers.contains_key(&t) {
                    return Err(CoreError::conflict("QR token collision"));
                }
                t
            }
            None => st.mint_unique_qr_token(),
        };
        let short_code = qr_token_to_short_label(&qr_token);

        let obj = ItemObject {
            id: id.clone(),
            workspace_id: ws_id.clone(),
            qr_token: qr_token.clone(),
            short_code: short_code.clone(),
            name: req.name,
            description: req.description,
            container_id: req.container_id,
            tag_ids: req.tag_ids,
            photo_rev: 0,
            created_at: now,
            updated_at: now,
            deleted_at: None,
        };

        st.objects.insert(id.clone(), obj.clone());
        st.stickers.insert(
            qr_token.clone(),
            QrSticker {
                qr_token,
                short_code,
                batch_id: None,
                status: StickerStatus::Claimed,
                workspace_id: Some(ws_id.clone()),
                target_type: Some(TargetType::Object),
                target_id: Some(id),
                bonus_slots_grant: 0,
                claimed_at: Some(now),
            },
        );
        let ws_mut = st.workspaces.get_mut(ws_id).expect("ws checked");
        ws_mut.item_count += 1;
        ws_mut.updated_at = now;

        Ok(CreateOutcome::Created(obj))
    }

    async fn replace_object(
        &self,
        ws_id: &EntityId16,
        id: &EntityId16,
        cmd: ReplaceObjectCmd,
    ) -> Result<ItemObject, CoreError> {
        let mut st = self.state.write().await;
        if let Some(cid) = &cmd.container_id {
            if !st
                .containers
                .get(cid)
                .is_some_and(|c| &c.workspace_id == ws_id && c.deleted_at.is_none())
            {
                return Err(CoreError::validation("Parent container not found"));
            }
        }
        for tid in &cmd.tag_ids {
            if !st
                .tags
                .get(tid)
                .is_some_and(|t| &t.workspace_id == ws_id && t.deleted_at.is_none())
            {
                return Err(CoreError::validation(format!("Unknown tagId '{}'", tid)));
            }
        }

        let now = st.next_ts();
        let o = st
            .objects
            .get_mut(id)
            .filter(|o| &o.workspace_id == ws_id && o.deleted_at.is_none())
            .ok_or(CoreError::NotFound)?;
        o.name = cmd.name;
        o.description = cmd.description;
        o.container_id = cmd.container_id;
        o.tag_ids = cmd.tag_ids;
        o.updated_at = now;
        Ok(o.clone())
    }

    async fn soft_delete_object(
        &self,
        ws_id: &EntityId16,
        id: &EntityId16,
    ) -> Result<DeleteReceipt, CoreError> {
        let mut st = self.state.write().await;
        let existing = st
            .objects
            .get(id)
            .filter(|o| &o.workspace_id == ws_id)
            .ok_or(CoreError::NotFound)?
            .clone();

        if let Some(deleted_at) = existing.deleted_at {
            return Ok(DeleteReceipt {
                id: id.clone(),
                deleted_at,
            });
        }

        let now = st.next_ts();
        if let Some(o) = st.objects.get_mut(id) {
            o.deleted_at = Some(now);
            o.updated_at = now;
        }
        if let Some(ws) = st.workspaces.get_mut(ws_id) {
            ws.item_count = ws.item_count.saturating_sub(1);
            ws.updated_at = now;
        }
        Ok(DeleteReceipt {
            id: id.clone(),
            deleted_at: now,
        })
    }

    async fn create_tag(
        &self,
        ws_id: &EntityId16,
        req: CreateTagCmd,
    ) -> Result<CreateOutcome<Tag>, CoreError> {
        let mut st = self.state.write().await;
        if let Some(id) = &req.id {
            if let Some(existing) = st.tags.get(id) {
                if &existing.workspace_id == ws_id {
                    return Ok(CreateOutcome::AlreadyExists(existing.clone()));
                }
                return Err(CoreError::conflict("Tag ID already exists"));
            }
        }
        if st.tags.values().any(|t| {
            &t.workspace_id == ws_id
                && t.deleted_at.is_none()
                && t.name.eq_ignore_ascii_case(&req.name)
        }) {
            return Err(CoreError::conflict(
                "Tag with this name already exists in workspace",
            ));
        }

        let now = st.next_ts();
        let id = req.id.unwrap_or_else(|| mint_entity_id(now));
        st.tag_has_cycle(ws_id, &id, req.parent_tag_id.as_ref())?;

        let tag = Tag {
            id: id.clone(),
            workspace_id: ws_id.clone(),
            name: req.name,
            description: req.description,
            parent_tag_id: req.parent_tag_id,
            created_at: now,
            updated_at: now,
            deleted_at: None,
        };
        st.tags.insert(id, tag.clone());
        Ok(CreateOutcome::Created(tag))
    }

    async fn replace_tag(
        &self,
        ws_id: &EntityId16,
        id: &EntityId16,
        cmd: ReplaceTagCmd,
    ) -> Result<Tag, CoreError> {
        let mut st = self.state.write().await;
        st.tag_has_cycle(ws_id, id, cmd.parent_tag_id.as_ref())?;
        if st.tags.values().any(|t| {
            &t.workspace_id == ws_id
                && &t.id != id
                && t.deleted_at.is_none()
                && t.name.eq_ignore_ascii_case(&cmd.name)
        }) {
            return Err(CoreError::conflict(
                "Tag with this name already exists in workspace",
            ));
        }

        let now = st.next_ts();
        let t = st
            .tags
            .get_mut(id)
            .filter(|t| &t.workspace_id == ws_id && t.deleted_at.is_none())
            .ok_or(CoreError::NotFound)?;
        t.name = cmd.name;
        t.description = cmd.description;
        t.parent_tag_id = cmd.parent_tag_id;
        t.updated_at = now;
        Ok(t.clone())
    }

    async fn soft_delete_tag(
        &self,
        ws_id: &EntityId16,
        id: &EntityId16,
    ) -> Result<DeleteReceipt, CoreError> {
        let mut st = self.state.write().await;
        let existing = st
            .tags
            .get(id)
            .filter(|t| &t.workspace_id == ws_id)
            .ok_or(CoreError::NotFound)?
            .clone();

        if let Some(deleted_at) = existing.deleted_at {
            return Ok(DeleteReceipt {
                id: id.clone(),
                deleted_at,
            });
        }

        let now = st.next_ts();
        let reparent_to = existing.parent_tag_id.clone();

        if let Some(t) = st.tags.get_mut(id) {
            t.deleted_at = Some(now);
            t.updated_at = now;
        }
        for t in st.tags.values_mut() {
            if &t.workspace_id == ws_id
                && t.deleted_at.is_none()
                && t.parent_tag_id.as_ref() == Some(id)
            {
                t.parent_tag_id = reparent_to.clone();
                t.updated_at = now;
            }
        }
        for o in st.objects.values_mut() {
            if &o.workspace_id == ws_id && o.tag_ids.contains(id) {
                o.tag_ids.retain(|tid| tid != id);
                o.updated_at = now;
            }
        }
        Ok(DeleteReceipt {
            id: id.clone(),
            deleted_at: now,
        })
    }

    async fn bump_photo_rev(
        &self,
        ws_id: &EntityId16,
        item_id: &EntityId16,
    ) -> Result<(u32, u64), CoreError> {
        let mut st = self.state.write().await;
        let now = st.next_ts();
        if let Some(c) = st
            .containers
            .get_mut(item_id)
            .filter(|c| &c.workspace_id == ws_id && c.deleted_at.is_none())
        {
            c.photo_rev += 1;
            c.updated_at = now;
            return Ok((c.photo_rev, now));
        }
        if let Some(o) = st
            .objects
            .get_mut(item_id)
            .filter(|o| &o.workspace_id == ws_id && o.deleted_at.is_none())
        {
            o.photo_rev += 1;
            o.updated_at = now;
            return Ok((o.photo_rev, now));
        }
        Err(CoreError::NotFound)
    }

    async fn lookup_qr(
        &self,
        qr_token: &QrToken6,
        caller_uid: &UserId,
    ) -> Result<Option<QrLookupResult>, CoreError> {
        let st = self.state.read().await;
        let Some(sticker) = st.stickers.get(qr_token) else {
            return Ok(None);
        };
        match sticker.status {
            StickerStatus::Void => Ok(None),
            StickerStatus::Unclaimed => {
                if let Some(ws_id) = &sticker.workspace_id {
                    let is_member = st
                        .workspaces
                        .get(ws_id)
                        .is_some_and(|w| w.roles.contains_key(caller_uid));
                    if !is_member {
                        return Ok(None);
                    }
                }
                Ok(Some(QrLookupResult::Unclaimed {
                    qr_token: sticker.qr_token.clone(),
                    short_code: sticker.short_code.clone(),
                }))
            }
            StickerStatus::Claimed => {
                let (Some(ws_id), Some(target_type), Some(target_id)) = (
                    sticker.workspace_id.clone(),
                    sticker.target_type,
                    sticker.target_id.clone(),
                ) else {
                    return Ok(None);
                };
                let is_member = st
                    .workspaces
                    .get(&ws_id)
                    .is_some_and(|w| w.roles.contains_key(caller_uid));
                if !is_member {
                    return Ok(None);
                }
                Ok(Some(QrLookupResult::Claimed {
                    qr_token: sticker.qr_token.clone(),
                    short_code: sticker.short_code.clone(),
                    workspace_id: ws_id,
                    target_type,
                    target_id,
                }))
            }
        }
    }

    async fn claim_sticker_atomic(
        &self,
        ws_id: &EntityId16,
        cmd: ClaimStickerCmd,
        item_limit: Option<u32>,
    ) -> Result<ClaimStickerResult, CoreError> {
        let mut st = self.state.write().await;
        if !st.workspaces.contains_key(ws_id) {
            return Err(CoreError::NotFound);
        }

        match cmd {
            ClaimStickerCmd::BindExisting {
                qr_token,
                target_type,
                target_id,
            } => {
                let sticker_opt = st.stickers.get(&qr_token).cloned();
                if let Some(ref s) = sticker_opt {
                    if s.status == StickerStatus::Void {
                        return Err(CoreError::NotFound);
                    }
                    if let Some(sw) = &s.workspace_id {
                        if sw != ws_id {
                            return Err(CoreError::conflict("Sticker belongs to another workspace"));
                        }
                    }
                    if s.status == StickerStatus::Claimed {
                        if s.target_type == Some(target_type)
                            && s.target_id.as_ref() == Some(&target_id)
                        {
                            let container = if target_type == TargetType::Container {
                                st.containers.get(&target_id).cloned()
                            } else {
                                None
                            };
                            let object = if target_type == TargetType::Object {
                                st.objects.get(&target_id).cloned()
                            } else {
                                None
                            };
                            return Ok(ClaimStickerResult {
                                sticker: s.clone(),
                                target_type,
                                container,
                                object,
                                bonus_slots_credited: 0,
                            });
                        }
                        return Err(CoreError::conflict("Sticker already claimed"));
                    }
                }

                let now = st.next_ts();
                let short_code = qr_token_to_short_label(&qr_token);
                let mut container_out = None;
                let mut object_out = None;

                match target_type {
                    TargetType::Container => {
                        let old_qr = {
                            let c = st
                                .containers
                                .get_mut(&target_id)
                                .filter(|c| &c.workspace_id == ws_id && c.deleted_at.is_none())
                                .ok_or(CoreError::NotFound)?;
                            let old = c.qr_token.clone();
                            c.qr_token = qr_token.clone();
                            c.short_code = short_code.clone();
                            c.updated_at = now;
                            container_out = Some(c.clone());
                            old
                        };
                        if let Some(old_s) = st.stickers.get_mut(&old_qr) {
                            old_s.status = StickerStatus::Void;
                        }
                    }
                    TargetType::Object => {
                        let old_qr = {
                            let o = st
                                .objects
                                .get_mut(&target_id)
                                .filter(|o| &o.workspace_id == ws_id && o.deleted_at.is_none())
                                .ok_or(CoreError::NotFound)?;
                            let old = o.qr_token.clone();
                            o.qr_token = qr_token.clone();
                            o.short_code = short_code.clone();
                            o.updated_at = now;
                            object_out = Some(o.clone());
                            old
                        };
                        if let Some(old_s) = st.stickers.get_mut(&old_qr) {
                            old_s.status = StickerStatus::Void;
                        }
                    }
                }

                let bonus = sticker_opt.as_ref().map(|s| s.bonus_slots_grant).unwrap_or(0);
                let claimed = QrSticker {
                    qr_token: qr_token.clone(),
                    short_code,
                    batch_id: sticker_opt.and_then(|s| s.batch_id),
                    status: StickerStatus::Claimed,
                    workspace_id: Some(ws_id.clone()),
                    target_type: Some(target_type),
                    target_id: Some(target_id),
                    bonus_slots_grant: bonus,
                    claimed_at: Some(now),
                };
                st.stickers.insert(qr_token, claimed.clone());
                if bonus > 0 {
                    if let Some(ws) = st.workspaces.get_mut(ws_id) {
                        ws.bonus_slots += bonus;
                    }
                }
                Ok(ClaimStickerResult {
                    sticker: claimed,
                    target_type,
                    container: container_out,
                    object: object_out,
                    bonus_slots_credited: bonus,
                })
            }
            ClaimStickerCmd::CreateNew {
                qr_token,
                target_type,
                id,
                name,
                description,
                parent_id,
                tag_ids,
            } => {
                let sticker_opt = st.stickers.get(&qr_token).cloned();
                if let Some(ref s) = sticker_opt {
                    if s.status == StickerStatus::Void {
                        return Err(CoreError::NotFound);
                    }
                    if let Some(sw) = &s.workspace_id {
                        if sw != ws_id {
                            return Err(CoreError::conflict("Sticker belongs to another workspace"));
                        }
                    }
                    if s.status == StickerStatus::Claimed {
                        if let Some(ref req_id) = id {
                            if s.target_type == Some(target_type)
                                && s.target_id.as_ref() == Some(req_id)
                            {
                                let container = if target_type == TargetType::Container {
                                    st.containers.get(req_id).cloned()
                                } else {
                                    None
                                };
                                let object = if target_type == TargetType::Object {
                                    st.objects.get(req_id).cloned()
                                } else {
                                    None
                                };
                                return Ok(ClaimStickerResult {
                                    sticker: s.clone(),
                                    target_type,
                                    container,
                                    object,
                                    bonus_slots_credited: 0,
                                });
                            }
                        }
                        return Err(CoreError::conflict("Sticker already claimed"));
                    }
                }

                let ws = st.workspaces.get(ws_id).ok_or(CoreError::NotFound)?;
                if let Some(limit) = item_limit {
                    if ws.item_count >= limit {
                        return Err(CoreError::limit_reached(
                            format!(
                                "Workspace item limit reached ({} / {}).",
                                ws.item_count, limit
                            ),
                            Some(serde_json::json!({
                                "resource": "items",
                                "current": ws.item_count,
                                "limit": limit
                            })),
                        ));
                    }
                }

                let now = st.next_ts();
                let entity_id = id.unwrap_or_else(|| mint_entity_id(now));
                let short_code = qr_token_to_short_label(&qr_token);
                let mut container_out = None;
                let mut object_out = None;

                match target_type {
                    TargetType::Container => {
                        st.container_has_cycle(ws_id, &entity_id, parent_id.as_ref())?;
                        let c = Container {
                            id: entity_id.clone(),
                            workspace_id: ws_id.clone(),
                            qr_token: qr_token.clone(),
                            short_code: short_code.clone(),
                            name,
                            description,
                            parent_container_id: parent_id,
                            photo_rev: 0,
                            created_at: now,
                            updated_at: now,
                            deleted_at: None,
                        };
                        st.containers.insert(entity_id.clone(), c.clone());
                        container_out = Some(c);
                    }
                    TargetType::Object => {
                        if let Some(cid) = &parent_id {
                            if !st
                                .containers
                                .get(cid)
                                .is_some_and(|c| &c.workspace_id == ws_id && c.deleted_at.is_none())
                            {
                                return Err(CoreError::validation("Parent container not found"));
                            }
                        }
                        for tid in &tag_ids {
                            if !st
                                .tags
                                .get(tid)
                                .is_some_and(|t| &t.workspace_id == ws_id && t.deleted_at.is_none())
                            {
                                return Err(CoreError::validation("Unknown tagId"));
                            }
                        }
                        let o = ItemObject {
                            id: entity_id.clone(),
                            workspace_id: ws_id.clone(),
                            qr_token: qr_token.clone(),
                            short_code: short_code.clone(),
                            name,
                            description,
                            container_id: parent_id,
                            tag_ids,
                            photo_rev: 0,
                            created_at: now,
                            updated_at: now,
                            deleted_at: None,
                        };
                        st.objects.insert(entity_id.clone(), o.clone());
                        object_out = Some(o);
                    }
                }

                let bonus = sticker_opt.as_ref().map(|s| s.bonus_slots_grant).unwrap_or(0);
                let claimed = QrSticker {
                    qr_token: qr_token.clone(),
                    short_code,
                    batch_id: sticker_opt.and_then(|s| s.batch_id),
                    status: StickerStatus::Claimed,
                    workspace_id: Some(ws_id.clone()),
                    target_type: Some(target_type),
                    target_id: Some(entity_id),
                    bonus_slots_grant: bonus,
                    claimed_at: Some(now),
                };
                st.stickers.insert(qr_token, claimed.clone());
                if let Some(ws) = st.workspaces.get_mut(ws_id) {
                    ws.item_count += 1;
                    ws.bonus_slots += bonus;
                    ws.updated_at = now;
                }

                Ok(ClaimStickerResult {
                    sticker: claimed,
                    target_type,
                    container: container_out,
                    object: object_out,
                    bonus_slots_credited: bonus,
                })
            }
        }
    }

    async fn mint_blank_stickers(
        &self,
        ws_id: &EntityId16,
        count: u16,
    ) -> Result<(EntityId16, Vec<QrSticker>), CoreError> {
        let mut st = self.state.write().await;
        if !st.workspaces.contains_key(ws_id) {
            return Err(CoreError::NotFound);
        }
        let now = st.next_ts();
        let batch_id = mint_entity_id(now);
        let existing: HashSet<QrToken6> = st.stickers.keys().cloned().collect();
        let pairs = mint_staggered_qr_tokens(count as usize, &existing);

        let mut stickers = Vec::with_capacity(pairs.len());
        for (qr_token, short_code) in pairs {
            let sticker = QrSticker {
                qr_token: qr_token.clone(),
                short_code,
                batch_id: Some(batch_id.clone()),
                status: StickerStatus::Unclaimed,
                workspace_id: Some(ws_id.clone()),
                target_type: None,
                target_id: None,
                bonus_slots_grant: 0,
                claimed_at: None,
            };
            st.stickers.insert(qr_token, sticker.clone());
            stickers.push(sticker);
        }
        Ok((batch_id, stickers))
    }

    async fn export_user_snapshot(&self, uid: &UserId) -> Result<AccountExportData, CoreError> {
        let st = self.state.read().await;
        let now = now_epoch_ms();
        let mut bundles = Vec::new();
        for ws in st.workspaces.values().filter(|w| w.roles.contains_key(uid)) {
            let containers = st
                .containers
                .values()
                .filter(|c| c.workspace_id == ws.id)
                .cloned()
                .collect();
            let objects = st
                .objects
                .values()
                .filter(|o| o.workspace_id == ws.id)
                .cloned()
                .collect();
            let tags = st
                .tags
                .values()
                .filter(|t| t.workspace_id == ws.id)
                .cloned()
                .collect();
            bundles.push(WorkspaceExportBundle {
                workspace: ws.to_summary(uid),
                containers,
                objects,
                tags,
            });
        }
        Ok(AccountExportData {
            uid: uid.clone(),
            exported_at: now,
            workspaces: bundles,
        })
    }

    async fn cascade_delete_account(&self, uid: &UserId) -> Result<Vec<EntityId16>, CoreError> {
        let mut st = self.state.write().await;
        let mut deleted_ws_ids = Vec::new();
        let ws_ids: Vec<EntityId16> = st
            .workspaces
            .values()
            .filter(|w| w.roles.contains_key(uid))
            .map(|w| w.id.clone())
            .collect();

        for ws_id in ws_ids {
            let remove_ws = st
                .workspaces
                .get(&ws_id)
                .is_some_and(|w| w.owner_uid == *uid);
            if remove_ws {
                st.workspaces.remove(&ws_id);
                st.containers.retain(|_, c| c.workspace_id != ws_id);
                st.objects.retain(|_, o| o.workspace_id != ws_id);
                st.tags.retain(|_, t| t.workspace_id != ws_id);
                st.stickers
                    .retain(|_, s| s.workspace_id.as_ref() != Some(&ws_id));
                deleted_ws_ids.push(ws_id);
            } else if let Some(ws) = st.workspaces.get_mut(&ws_id) {
                ws.roles.remove(uid);
            }
        }
        st.users.remove(uid);
        Ok(deleted_ws_ids)
    }
}

#[async_trait]
impl EntitlementProvider for InMemoryInventoryStore {
    fn supports_in_app_billing(&self) -> bool {
        self.in_app_billing
    }

    async fn resolve_limits(
        &self,
        ws_id: &EntityId16,
        _uid: &UserId,
    ) -> Result<WorkspaceLimits, CoreError> {
        let st = self.state.read().await;
        let ws = st.workspaces.get(ws_id).ok_or(CoreError::NotFound)?;
        Ok(WorkspaceLimits {
            plan: ws.plan,
            item_limit: ws.item_limit,
            bonus_slots: ws.bonus_slots,
            member_limit: ws.member_limit,
            ai_limit_month: ws.ai_limit_month,
        })
    }

    async fn consume_ai_quota(
        &self,
        ws_id: &EntityId16,
        _uid: &UserId,
    ) -> Result<(u32, u32), CoreError> {
        let mut st = self.state.write().await;
        let ws = st.workspaces.get_mut(ws_id).ok_or(CoreError::NotFound)?;
        if ws.ai_used_month >= ws.ai_limit_month {
            return Err(CoreError::limit_reached(
                format!(
                    "Monthly AI quota reached ({} / {}).",
                    ws.ai_used_month, ws.ai_limit_month
                ),
                Some(serde_json::json!({
                    "resource": "ai",
                    "current": ws.ai_used_month,
                    "limit": ws.ai_limit_month
                })),
            ));
        }
        ws.ai_used_month += 1;
        Ok((ws.ai_used_month, ws.ai_limit_month))
    }
}

#[async_trait]
impl WorkspaceInviteStore for InMemoryInventoryStore {
    async fn create_workspace(
        &self,
        owner: &AuthIdentity,
        name: &str,
        max_owned: u32,
    ) -> Result<WorkspaceSummary, CoreError> {
        let mut st = self.state.write().await;
        let owned = st
            .workspaces
            .values()
            .filter(|w| w.owner_uid == owner.uid)
            .count() as u32;
        if owned >= max_owned {
            return Err(CoreError::limit_reached(
                "Workspace limit reached",
                Some(serde_json::json!({ "resource": "workspaces", "current": owned, "limit": max_owned })),
            ));
        }
        let now = st.next_ts();
        let ws_id = mint_entity_id(now);
        let (item_limit, member_limit, ai_limit_month) = plan_defaults(self.default_plan);
        let mut roles = HashMap::new();
        roles.insert(owner.uid.clone(), WorkspaceRole::Owner);
        let rec = WsRecord {
            id: ws_id.clone(),
            name: name.to_string(),
            owner_uid: owner.uid.clone(),
            plan: self.default_plan,
            billing_provider: BillingProvider::None,
            item_limit,
            bonus_slots: 0,
            member_limit,
            ai_used_month: 0,
            ai_limit_month,
            roles,
            item_count: 0,
            updated_at: now,
        };
        let summary = rec.to_summary(&owner.uid);
        st.workspaces.insert(ws_id, rec);
        Ok(summary)
    }

    async fn create_invite(
        &self,
        ws_id: &EntityId16,
        _creator: &UserId,
        role: WorkspaceRole,
        expires_at: u64,
        max_uses: u16,
    ) -> Result<WorkspaceInvite, CoreError> {
        let mut st = self.state.write().await;
        if !st.workspaces.contains_key(ws_id) {
            return Err(CoreError::NotFound);
        }
        let token = mint_invite_token();
        let invite = WorkspaceInvite {
            invite_token: token.clone(),
            invite_url: format!("https://qr-storage.net/invite/{}", token),
            workspace_id: ws_id.clone(),
            role,
            expires_at,
            max_uses,
        };
        st.invites.insert(
            token,
            InviteRecord {
                invite: invite.clone(),
                used_count: 0,
            },
        );
        Ok(invite)
    }

    async fn accept_invite(
        &self,
        token: &InviteToken,
        user: &AuthIdentity,
    ) -> Result<WorkspaceSummary, CoreError> {
        let mut st = self.state.write().await;
        let now = now_epoch_ms();
        let (ws_id, role) = {
            let rec = st.invites.get(token).ok_or(CoreError::NotFound)?;
            if rec.invite.expires_at < now || rec.used_count >= rec.invite.max_uses {
                return Err(CoreError::conflict("Invite expired or exhausted"));
            }
            (rec.invite.workspace_id.clone(), rec.invite.role)
        };

        let ws = st.workspaces.get_mut(&ws_id).ok_or(CoreError::NotFound)?;
        if !ws.roles.contains_key(&user.uid) && (ws.roles.len() as u32) >= ws.member_limit {
            return Err(CoreError::limit_reached(
                "Workspace member limit reached",
                Some(serde_json::json!({
                    "resource": "members",
                    "current": ws.roles.len(),
                    "limit": ws.member_limit
                })),
            ));
        }
        ws.roles.insert(user.uid.clone(), role);
        let summary = ws.to_summary(&user.uid);
        if let Some(rec) = st.invites.get_mut(token) {
            rec.used_count += 1;
        }
        Ok(summary)
    }

    async fn remove_member(
        &self,
        ws_id: &EntityId16,
        target_uid: &UserId,
    ) -> Result<(), CoreError> {
        let mut st = self.state.write().await;
        let ws = st.workspaces.get_mut(ws_id).ok_or(CoreError::NotFound)?;
        if &ws.owner_uid == target_uid {
            return Err(CoreError::validation("Cannot remove workspace owner"));
        }
        if ws.roles.remove(target_uid).is_none() {
            return Err(CoreError::NotFound);
        }
        Ok(())
    }
}

/// In-memory `MediaStore`.
#[derive(Default)]
pub struct InMemoryMediaStore {
    blobs: RwLock<HashMap<(EntityId16, EntityId16), Bytes>>,
}

impl InMemoryMediaStore {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl MediaStore for InMemoryMediaStore {
    async fn put_webp(
        &self,
        ws_id: &EntityId16,
        item_id: &EntityId16,
        bytes: Bytes,
    ) -> Result<(), CoreError> {
        self.blobs
            .write()
            .await
            .insert((ws_id.clone(), item_id.clone()), bytes);
        Ok(())
    }

    async fn get_webp(
        &self,
        ws_id: &EntityId16,
        item_id: &EntityId16,
        photo_rev: u32,
    ) -> Result<MediaFetch, CoreError> {
        let data = self
            .blobs
            .read()
            .await
            .get(&(ws_id.clone(), item_id.clone()))
            .cloned()
            .ok_or(CoreError::NotFound)?;
        Ok(MediaFetch::Bytes {
            data,
            content_type: "image/webp",
            etag: format!("\"rev-{}\"", photo_rev),
        })
    }

    async fn delete_webp(&self, ws_id: &EntityId16, item_id: &EntityId16) -> Result<(), CoreError> {
        self.blobs
            .write()
            .await
            .remove(&(ws_id.clone(), item_id.clone()));
        Ok(())
    }

    async fn delete_workspace_prefix(&self, ws_id: &EntityId16) -> Result<(), CoreError> {
        self.blobs.write().await.retain(|(w, _), _| w != ws_id);
        Ok(())
    }
}

/// Mock `VisionAiProvider` returning deterministic suggestion + capturing input JPEG bytes.
#[derive(Default)]
pub struct MockVisionAiProvider {
    pub last_jpeg: RwLock<Option<Bytes>>,
}

#[async_trait]
impl VisionAiProvider for MockVisionAiProvider {
    async fn describe_item(
        &self,
        jpeg_bytes: Bytes,
        existing_tags: &[TagPromptItem],
    ) -> Result<AiSuggestion, CoreError> {
        *self.last_jpeg.write().await = Some(jpeg_bytes);
        let first_tag = existing_tags.first().map(|t| t.id.clone()).into_iter().collect();
        Ok(AiSuggestion {
            name: "Cordless Drill".to_string(),
            description: "Portable power drill photographed for storage inventory.".to_string(),
            tag_ids: first_tag,
        })
    }
}

/// Mock `CloudPrintBridge` for unit/router tests.
pub struct MockCloudPrintBridge {
    pub online: RwLock<bool>,
    pub dispatched_jobs: RwLock<Vec<PrintDispatchCmd>>,
}

impl Default for MockCloudPrintBridge {
    fn default() -> Self {
        Self {
            online: RwLock::new(true),
            dispatched_jobs: RwLock::new(Vec::new()),
        }
    }
}

#[async_trait]
impl CloudPrintBridge for MockCloudPrintBridge {
    async fn handle_ws_upgrade(&self, _ws: WebSocket, _query: BridgeWsQuery) {}

    async fn pair_bridge(
        &self,
        _ws_id: &EntityId16,
        pairing_code: &str,
        device_name: &str,
    ) -> Result<BridgePairedReceipt, CoreError> {
        if pairing_code == "EXPIRED" {
            return Err(CoreError::NotFound);
        }
        let now = now_epoch_ms();
        Ok(BridgePairedReceipt {
            bridge_id: mint_entity_id(now),
            device_name: device_name.to_string(),
            paired_at: now,
        })
    }

    async fn dispatch_print(
        &self,
        _ws_id: &EntityId16,
        job: PrintDispatchCmd,
    ) -> Result<PrintReceipt, CoreError> {
        if !*self.online.read().await {
            return Err(CoreError::printer_offline("Bridge or printer is offline"));
        }
        self.dispatched_jobs.write().await.push(job);
        let now = now_epoch_ms();
        Ok(PrintReceipt {
            job_id: mint_entity_id(now),
            status: "printed".to_string(),
            printed_at: now,
        })
    }
}
