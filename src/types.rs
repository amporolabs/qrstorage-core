use serde::{Deserialize, Serialize};

use crate::error::CoreError;
use crate::ids::{EntityId16, InviteToken, QrToken6, ShortLabel3, UserId};

pub const DEFAULT_MAX_UPLOAD_BYTES: usize = 10 * 1024 * 1024; // 10 MiB

/// Trims and validates a single-line non-control UTF-8 string within `[min, max]` Unicode scalar count.
pub fn validate_single_line_text(
    field: &str,
    raw: &str,
    min_chars: usize,
    max_chars: usize,
) -> Result<String, CoreError> {
    let trimmed = raw.trim();
    if trimmed.chars().any(|c| (c as u32) < 0x20) {
        return Err(CoreError::validation(format!(
            "Field '{}' contains invalid control characters",
            field
        )));
    }
    let len = trimmed.chars().count();
    if len < min_chars || len > max_chars {
        return Err(CoreError::validation(format!(
            "Field '{}' length must be between {} and {} characters",
            field, min_chars, max_chars
        )));
    }
    Ok(trimmed.to_string())
}

/// Trims and validates an optional multi-line description (`\n` allowed, other `\x00-\x1F` rejected).
pub fn validate_description_text(
    field: &str,
    raw: Option<String>,
    max_chars: usize,
) -> Result<Option<String>, CoreError> {
    let Some(s) = raw else {
        return Ok(None);
    };
    let normalized = s.replace("\r\n", "\n");
    let trimmed = normalized.trim();
    if trimmed.chars().any(|c| (c as u32) < 0x20 && c != '\n') {
        return Err(CoreError::validation(format!(
            "Field '{}' contains invalid control characters",
            field
        )));
    }
    let len = trimmed.chars().count();
    if len > max_chars {
        return Err(CoreError::validation(format!(
            "Field '{}' exceeds maximum length of {} characters",
            field, max_chars
        )));
    }
    if trimmed.is_empty() {
        Ok(None)
    } else {
        Ok(Some(trimmed.to_string()))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanTier {
    Selfhosted,
    Free,
    Pro,
    Team,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BillingProvider {
    None,
    Stripe,
    GooglePlay,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceRole {
    Owner,
    Editor,
    Viewer,
}

impl WorkspaceRole {
    pub const fn can_edit(self) -> bool {
        matches!(self, Self::Owner | Self::Editor)
    }

    pub const fn is_owner(self) -> bool {
        matches!(self, Self::Owner)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetType {
    Container,
    Object,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StickerStatus {
    Unclaimed,
    Claimed,
    Void,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PdfTemplate {
    A4Plain,
    A4L7160,
    A4L4736,
    #[serde(rename = "letter_5160")]
    Letter5160,
    #[serde(rename = "letter_5163")]
    Letter5163,
}

impl PdfTemplate {
    pub const fn as_slug(self) -> &'static str {
        match self {
            Self::A4Plain => "a4_plain",
            Self::A4L7160 => "a4_l7160",
            Self::A4L4736 => "a4_l4736",
            Self::Letter5160 => "letter_5160",
            Self::Letter5163 => "letter_5163",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PdfMode {
    Items,
    BlankClaimable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LabelSizeMm {
    #[serde(rename = "38")]
    Mm38,
    #[serde(rename = "62")]
    Mm62,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LabelLayout {
    Micro,
    Small,
    Medium,
    Large,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AuthMethod {
    #[serde(rename = "password")]
    Password,
    #[serde(rename = "google")]
    Google,
    #[serde(rename = "staticToken")]
    StaticToken,
    #[serde(rename = "oidcPair")]
    OidcPair,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Capabilities {
    pub ai_describe: bool,
    pub shared_workspaces: bool,
    pub multi_workspace: bool,
    pub cloud_print_bridge: bool,
    pub lan_print_bridge: bool,
    pub in_app_billing: bool,
    pub auth_methods: Vec<AuthMethod>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AuthIdentity {
    pub uid: UserId,
    pub email: Option<String>,
    pub display_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AuthTokenPair {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_at: Option<u64>,
    pub identity: AuthIdentity,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AuthSession {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_at: Option<u64>,
    pub user: UserProfile,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UserProfile {
    pub uid: UserId,
    pub email: Option<String>,
    pub display_name: Option<String>,
    pub default_workspace_id: EntityId16,
    pub created_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceSummary {
    pub id: EntityId16,
    pub name: String,
    pub role: WorkspaceRole,
    pub plan: PlanTier,
    pub billing_provider: BillingProvider,
    pub current_period_end: Option<u64>,
    pub cancel_at_period_end: bool,
    pub item_count: u32,
    pub item_limit: Option<u32>,
    pub bonus_slots: u32,
    pub member_count: u32,
    pub member_limit: u32,
    pub ai_used_month: u32,
    pub ai_limit_month: u32,
    pub updated_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Container {
    pub id: EntityId16,
    pub workspace_id: EntityId16,
    pub qr_token: QrToken6,
    pub short_code: ShortLabel3,
    pub name: String,
    pub description: Option<String>,
    pub parent_container_id: Option<EntityId16>,
    pub photo_rev: u32,
    pub created_at: u64,
    pub updated_at: u64,
    pub deleted_at: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ItemObject {
    pub id: EntityId16,
    pub workspace_id: EntityId16,
    pub qr_token: QrToken6,
    pub short_code: ShortLabel3,
    pub name: String,
    pub description: Option<String>,
    pub container_id: Option<EntityId16>,
    pub tag_ids: Vec<EntityId16>,
    pub photo_rev: u32,
    pub created_at: u64,
    pub updated_at: u64,
    pub deleted_at: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Tag {
    pub id: EntityId16,
    pub workspace_id: EntityId16,
    pub name: String,
    pub description: Option<String>,
    pub parent_tag_id: Option<EntityId16>,
    pub created_at: u64,
    pub updated_at: u64,
    pub deleted_at: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct QrSticker {
    pub qr_token: QrToken6,
    pub short_code: ShortLabel3,
    pub batch_id: Option<EntityId16>,
    pub status: StickerStatus,
    pub workspace_id: Option<EntityId16>,
    pub target_type: Option<TargetType>,
    pub target_id: Option<EntityId16>,
    pub bonus_slots_grant: u32,
    pub claimed_at: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AiSuggestion {
    pub name: String,
    pub description: String,
    pub tag_ids: Vec<EntityId16>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SyncPage {
    pub server_time: u64,
    pub has_more: bool,
    pub next_since: u64,
    pub workspace: WorkspaceSummary,
    pub containers: Vec<Container>,
    pub objects: Vec<ItemObject>,
    pub tags: Vec<Tag>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum QrLookupResult {
    #[serde(rename_all = "camelCase")]
    Unclaimed {
        qr_token: QrToken6,
        short_code: ShortLabel3,
    },
    #[serde(rename_all = "camelCase")]
    Claimed {
        qr_token: QrToken6,
        short_code: ShortLabel3,
        workspace_id: EntityId16,
        target_type: TargetType,
        target_id: EntityId16,
    },
}

fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Option::<T>::deserialize(deserializer).map(Option::unwrap_or_default)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum ClaimStickerCmd {
    #[serde(rename_all = "camelCase")]
    BindExisting {
        qr_token: QrToken6,
        target_type: TargetType,
        target_id: EntityId16,
    },
    #[serde(rename_all = "camelCase")]
    CreateNew {
        qr_token: QrToken6,
        target_type: TargetType,
        #[serde(default)]
        id: Option<EntityId16>,
        name: String,
        #[serde(default)]
        description: Option<String>,
        #[serde(default)]
        parent_id: Option<EntityId16>,
        #[serde(default, deserialize_with = "deserialize_null_default")]
        tag_ids: Vec<EntityId16>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ClaimStickerResult {
    pub sticker: QrSticker,
    pub target_type: TargetType,
    pub container: Option<Container>,
    pub object: Option<ItemObject>,
    pub bonus_slots_credited: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DeleteReceipt {
    pub id: EntityId16,
    pub deleted_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MediaUploadReceipt {
    pub item_id: EntityId16,
    pub photo_rev: u32,
    pub content_type: String,
    pub bytes: usize,
    pub updated_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LabelPdfRequest {
    pub template: PdfTemplate,
    pub mode: PdfMode,
    #[serde(default)]
    pub item_ids: Option<Vec<EntityId16>>,
    #[serde(default)]
    pub blank_count: Option<u16>,
    #[serde(default)]
    pub start_cell: Option<u16>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LabelTarget {
    pub id: EntityId16,
    pub qr_token: QrToken6,
    pub short_code: ShortLabel3,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CreateContainerCmd {
    #[serde(default)]
    pub id: Option<EntityId16>,
    #[serde(default)]
    pub qr_token: Option<QrToken6>,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub parent_container_id: Option<EntityId16>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ReplaceContainerCmd {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub parent_container_id: Option<EntityId16>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CreateObjectCmd {
    #[serde(default)]
    pub id: Option<EntityId16>,
    #[serde(default)]
    pub qr_token: Option<QrToken6>,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub container_id: Option<EntityId16>,
    #[serde(default)]
    pub tag_ids: Vec<EntityId16>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ReplaceObjectCmd {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub container_id: Option<EntityId16>,
    #[serde(default)]
    pub tag_ids: Vec<EntityId16>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CreateTagCmd {
    #[serde(default)]
    pub id: Option<EntityId16>,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub parent_tag_id: Option<EntityId16>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ReplaceTagCmd {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub parent_tag_id: Option<EntityId16>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceExportBundle {
    pub workspace: WorkspaceSummary,
    pub containers: Vec<Container>,
    pub objects: Vec<ItemObject>,
    pub tags: Vec<Tag>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AccountExportData {
    pub uid: UserId,
    pub exported_at: u64,
    pub workspaces: Vec<WorkspaceExportBundle>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceLimits {
    pub plan: PlanTier,
    pub item_limit: Option<u32>,
    pub bonus_slots: u32,
    pub member_limit: u32,
    pub ai_limit_month: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TagPromptItem {
    pub id: EntityId16,
    pub name: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BridgeWsQuery {
    pub mode: Option<String>,
    #[serde(skip)]
    pub bearer_token: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BridgePairedReceipt {
    pub bridge_id: EntityId16,
    pub device_name: String,
    pub paired_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PrintDispatchCmd {
    pub item_id: EntityId16,
    pub qr_url: String,
    pub short_code: ShortLabel3,
    pub name: Option<String>,
    pub footer: Option<String>,
    pub label_size: LabelSizeMm,
    pub label_layout: LabelLayout,
    pub bridge_id: Option<EntityId16>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PrintReceipt {
    pub job_id: EntityId16,
    pub status: String,
    pub printed_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceInvite {
    pub invite_token: InviteToken,
    pub invite_url: String,
    pub workspace_id: EntityId16,
    pub role: WorkspaceRole,
    pub expires_at: u64,
    pub max_uses: u16,
}

#[derive(Debug, Clone)]
pub struct CoreConfig {
    pub version: String,
    pub qr_base_url: String,
    pub max_upload_bytes: usize,
}

impl Default for CoreConfig {
    fn default() -> Self {
        Self {
            version: env!("CARGO_PKG_VERSION").to_string(),
            qr_base_url: "https://q3.lu".to_string(),
            max_upload_bytes: DEFAULT_MAX_UPLOAD_BYTES,
        }
    }
}

impl CoreConfig {
    /// Builds the full QR URL (`https://q3.lu/<QrToken6>` or `{qr_base_url}/<QrToken6>`).
    pub fn qr_url_for(&self, token: &QrToken6) -> String {
        let base = self.qr_base_url.trim_end_matches('/');
        format!("{}/{}", base, token.as_str())
    }
}

/// WebSocket frames sent from `qrstorage-bridge` -> `qrstorage-cloud`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum BridgeToServer {
    #[serde(rename_all = "camelCase")]
    Hello {
        bridge_version: String,
        printer_model: String,
        printer_ready: bool,
        tape_mm: LabelSizeMm,
    },
    #[serde(rename_all = "camelCase")]
    PrintResult {
        job_id: EntityId16,
        status: String,
        error_code: Option<String>,
        error_message: Option<String>,
        completed_at: u64,
    },
    #[serde(rename_all = "camelCase")]
    Pong {
        ts: u64,
        printer_ready: bool,
    },
}

/// WebSocket frames sent from `qrstorage-cloud` -> `qrstorage-bridge`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ServerToBridge {
    #[serde(rename_all = "camelCase")]
    PairCodeIssued {
        pairing_code: String,
        expires_at: u64,
    },
    #[serde(rename_all = "camelCase")]
    PairingComplete {
        bridge_id: EntityId16,
        workspace_id: EntityId16,
        bridge_token: String,
        paired_at: u64,
    },
    #[serde(rename_all = "camelCase")]
    PrintJob {
        job_id: EntityId16,
        qr_url: String,
        short_code: ShortLabel3,
        name: Option<String>,
        footer: Option<String>,
        label_size: LabelSizeMm,
        label_layout: LabelLayout,
    },
    #[serde(rename_all = "camelCase")]
    Ping { ts: u64 },
}
