use std::sync::Arc;

use async_trait::async_trait;
use axum::extract::ws::WebSocket;
use bytes::Bytes;
use http::HeaderMap;

use crate::error::CoreError;
use crate::ids::{EntityId16, InviteToken, QrToken6, UserId};
use crate::types::{
    AccountExportData, AiSuggestion, AuthIdentity, AuthMethod, AuthTokenPair,
    BridgePairedReceipt, BridgeWsQuery, Capabilities, ClaimStickerCmd, ClaimStickerResult,
    Container, CoreConfig, CreateContainerCmd, CreateObjectCmd, CreateTagCmd, DeleteReceipt,
    ItemObject, LabelTarget, PrintDispatchCmd, PrintReceipt, QrLookupResult, QrSticker,
    ReplaceContainerCmd, ReplaceObjectCmd, ReplaceTagCmd, SyncPage, Tag, TagPromptItem,
    UserProfile, WorkspaceInvite, WorkspaceLimits, WorkspaceRole, WorkspaceSummary,
};

#[async_trait]
pub trait AuthProvider: Send + Sync {
    /// Advertised in `/v1/health` and `/v1/me` so clients render matching login UI.
    fn supported_methods(&self) -> Vec<AuthMethod>;

    /// Extracts and verifies Bearer credentials from HTTP headers.
    async fn authenticate(&self, headers: &HeaderMap) -> Result<AuthIdentity, CoreError>;

    async fn register_password(
        &self,
        _email: &str,
        _password: &str,
        _display_name: Option<&str>,
    ) -> Result<AuthTokenPair, CoreError> {
        Err(CoreError::NotFound)
    }

    async fn login_password(
        &self,
        _email: &str,
        _password: &str,
    ) -> Result<AuthTokenPair, CoreError> {
        Err(CoreError::NotFound)
    }

    async fn login_google(&self, _google_id_token: &str) -> Result<AuthTokenPair, CoreError> {
        Err(CoreError::NotFound)
    }

    async fn refresh_session(&self, _refresh_token: &str) -> Result<AuthTokenPair, CoreError> {
        Err(CoreError::NotFound)
    }

    async fn logout(&self, _uid: &UserId, _refresh_token: Option<&str>) -> Result<(), CoreError> {
        Ok(())
    }

    async fn delete_auth_user(&self, uid: &UserId) -> Result<(), CoreError>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CreateOutcome<T> {
    Created(T),
    AlreadyExists(T),
}

impl<T> CreateOutcome<T> {
    pub fn is_created(&self) -> bool {
        matches!(self, Self::Created(_))
    }

    pub fn into_inner(self) -> T {
        match self {
            Self::Created(v) | Self::AlreadyExists(v) => v,
        }
    }
}

#[async_trait]
pub trait InventoryStore: Send + Sync {
    async fn ensure_user_and_default_workspace(
        &self,
        id: &AuthIdentity,
    ) -> Result<UserProfile, CoreError>;

    async fn update_user_profile(
        &self,
        uid: &UserId,
        display_name: Option<String>,
    ) -> Result<UserProfile, CoreError>;

    async fn list_user_workspaces(&self, uid: &UserId) -> Result<Vec<WorkspaceSummary>, CoreError>;

    async fn get_member_role(
        &self,
        ws_id: &EntityId16,
        uid: &UserId,
    ) -> Result<Option<WorkspaceRole>, CoreError>;

    async fn sync_since(
        &self,
        ws_id: &EntityId16,
        since: u64,
        limit: u32,
    ) -> Result<SyncPage, CoreError>;

    async fn list_active_tags(&self, ws_id: &EntityId16) -> Result<Vec<Tag>, CoreError>;

    async fn get_label_targets(
        &self,
        ws_id: &EntityId16,
        ids: &[EntityId16],
    ) -> Result<Vec<LabelTarget>, CoreError>;

    /// Returns `Some(photo_rev)` if the active container or object exists in `ws_id`, or `None` if missing/deleted.
    async fn get_photo_rev(
        &self,
        ws_id: &EntityId16,
        item_id: &EntityId16,
    ) -> Result<Option<u32>, CoreError>;

    async fn create_container_checked(
        &self,
        ws_id: &EntityId16,
        req: CreateContainerCmd,
        item_limit: Option<u32>,
    ) -> Result<CreateOutcome<Container>, CoreError>;

    async fn replace_container(
        &self,
        ws_id: &EntityId16,
        id: &EntityId16,
        cmd: ReplaceContainerCmd,
    ) -> Result<Container, CoreError>;

    async fn soft_delete_container(
        &self,
        ws_id: &EntityId16,
        id: &EntityId16,
    ) -> Result<DeleteReceipt, CoreError>;

    async fn create_object_checked(
        &self,
        ws_id: &EntityId16,
        req: CreateObjectCmd,
        item_limit: Option<u32>,
    ) -> Result<CreateOutcome<ItemObject>, CoreError>;

    async fn replace_object(
        &self,
        ws_id: &EntityId16,
        id: &EntityId16,
        cmd: ReplaceObjectCmd,
    ) -> Result<ItemObject, CoreError>;

    async fn soft_delete_object(
        &self,
        ws_id: &EntityId16,
        id: &EntityId16,
    ) -> Result<DeleteReceipt, CoreError>;

    async fn create_tag(
        &self,
        ws_id: &EntityId16,
        req: CreateTagCmd,
    ) -> Result<CreateOutcome<Tag>, CoreError>;

    async fn replace_tag(
        &self,
        ws_id: &EntityId16,
        id: &EntityId16,
        cmd: ReplaceTagCmd,
    ) -> Result<Tag, CoreError>;

    async fn soft_delete_tag(
        &self,
        ws_id: &EntityId16,
        id: &EntityId16,
    ) -> Result<DeleteReceipt, CoreError>;

    async fn bump_photo_rev(
        &self,
        ws_id: &EntityId16,
        item_id: &EntityId16,
    ) -> Result<(u32, u64), CoreError>;

    async fn lookup_qr(
        &self,
        qr_token: &QrToken6,
        caller_uid: &UserId,
    ) -> Result<Option<QrLookupResult>, CoreError>;

    async fn claim_sticker_atomic(
        &self,
        ws_id: &EntityId16,
        cmd: ClaimStickerCmd,
        item_limit: Option<u32>,
    ) -> Result<ClaimStickerResult, CoreError>;

    async fn mint_blank_stickers(
        &self,
        ws_id: &EntityId16,
        count: u16,
    ) -> Result<(EntityId16, Vec<QrSticker>), CoreError>;

    async fn export_user_snapshot(&self, uid: &UserId) -> Result<AccountExportData, CoreError>;

    async fn cascade_delete_account(&self, uid: &UserId) -> Result<Vec<EntityId16>, CoreError>;
}

#[derive(Debug, Clone)]
pub enum MediaFetch {
    Bytes {
        data: Bytes,
        content_type: &'static str,
        etag: String,
    },
    RedirectUrl {
        url: String,
    },
}

#[async_trait]
pub trait MediaStore: Send + Sync {
    async fn put_webp(
        &self,
        ws_id: &EntityId16,
        item_id: &EntityId16,
        bytes: Bytes,
    ) -> Result<(), CoreError>;

    async fn get_webp(
        &self,
        ws_id: &EntityId16,
        item_id: &EntityId16,
        photo_rev: u32,
    ) -> Result<MediaFetch, CoreError>;

    async fn get_webp_bytes(
        &self,
        ws_id: &EntityId16,
        item_id: &EntityId16,
    ) -> Result<Option<Vec<u8>>, CoreError> {
        match self.get_webp(ws_id, item_id, 0).await {
            Ok(MediaFetch::Bytes { data, .. }) => Ok(Some(data.to_vec())),
            Ok(MediaFetch::RedirectUrl { .. })
            | Err(CoreError::NotFound)
            | Err(CoreError::NotFoundWithMessage { .. }) => Ok(None),
            Err(e) => Err(e),
        }
    }

    async fn delete_webp(&self, ws_id: &EntityId16, item_id: &EntityId16) -> Result<(), CoreError>;

    async fn delete_workspace_prefix(&self, ws_id: &EntityId16) -> Result<(), CoreError>;
}

#[async_trait]
pub trait EntitlementProvider: Send + Sync {
    fn supports_in_app_billing(&self) -> bool {
        false
    }

    async fn resolve_limits(
        &self,
        ws_id: &EntityId16,
        uid: &UserId,
    ) -> Result<WorkspaceLimits, CoreError>;

    async fn consume_ai_quota(
        &self,
        ws_id: &EntityId16,
        uid: &UserId,
    ) -> Result<(u32, u32), CoreError>;
}

#[async_trait]
pub trait VisionAiProvider: Send + Sync {
    async fn describe_item(
        &self,
        jpeg_bytes: Bytes,
        existing_tags: &[TagPromptItem],
    ) -> Result<AiSuggestion, CoreError>;
}

#[async_trait]
pub trait CloudPrintBridge: Send + Sync {
    async fn handle_ws_upgrade(&self, ws: WebSocket, query: BridgeWsQuery);

    async fn pair_bridge(
        &self,
        ws_id: &EntityId16,
        pairing_code: &str,
        device_name: &str,
    ) -> Result<BridgePairedReceipt, CoreError>;

    async fn dispatch_print(
        &self,
        ws_id: &EntityId16,
        job: PrintDispatchCmd,
    ) -> Result<PrintReceipt, CoreError>;
}

#[async_trait]
pub trait WorkspaceInviteStore: Send + Sync {
    async fn create_workspace(
        &self,
        owner: &AuthIdentity,
        name: &str,
        max_owned: u32,
    ) -> Result<WorkspaceSummary, CoreError>;

    async fn create_invite(
        &self,
        ws_id: &EntityId16,
        creator: &UserId,
        role: WorkspaceRole,
        expires_at: u64,
        max_uses: u16,
    ) -> Result<WorkspaceInvite, CoreError>;

    async fn accept_invite(
        &self,
        token: &InviteToken,
        user: &AuthIdentity,
    ) -> Result<WorkspaceSummary, CoreError>;

    async fn remove_member(
        &self,
        ws_id: &EntityId16,
        target_uid: &UserId,
    ) -> Result<(), CoreError>;
}

#[derive(Clone)]
pub struct AppServices {
    pub config: CoreConfig,
    pub auth: Arc<dyn AuthProvider>,
    pub store: Arc<dyn InventoryStore>,
    pub media: Arc<dyn MediaStore>,
    pub entitlements: Arc<dyn EntitlementProvider>,
    pub vision_ai: Option<Arc<dyn VisionAiProvider>>,
    pub print_bridge: Option<Arc<dyn CloudPrintBridge>>,
    pub workspace_invites: Option<Arc<dyn WorkspaceInviteStore>>,
}

impl AppServices {
    pub fn capabilities(&self) -> Capabilities {
        Capabilities {
            ai_describe: self.vision_ai.is_some(),
            shared_workspaces: self.workspace_invites.is_some(),
            multi_workspace: self.workspace_invites.is_some(),
            cloud_print_bridge: self.print_bridge.is_some(),
            lan_print_bridge: true,
            in_app_billing: self.entitlements.supports_in_app_billing(),
            auth_methods: self.auth.supported_methods(),
        }
    }
}
