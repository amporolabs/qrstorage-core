use std::io::{Cursor, Write};
use std::sync::Arc;

use bytes::Bytes;
use serde::Serialize;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

use crate::error::CoreError;
use crate::ids::EntityId16;
use crate::traits::MediaStore;
use crate::types::{AccountExportData, Container, ItemObject, Tag, WorkspaceSummary};

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ExportManifest<'a> {
    exported_at: u64,
    schema_version: u32,
    uid: &'a str,
    workspaces: Vec<&'a WorkspaceSummary>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct WorkspaceInventoryJson<'a> {
    workspace: &'a WorkspaceSummary,
    containers: &'a [Container],
    objects: &'a [ItemObject],
    tags: &'a [Tag],
}

/// Builds a full GDPR export ZIP archive containing:
/// - `manifest.json`
/// - `{wsId}/inventory.json`
/// - `{wsId}/containers.csv`
/// - `{wsId}/objects.csv`
/// - `{wsId}/tags.csv`
/// - `{wsId}/photos/{itemId}.webp`
pub async fn build_account_export_zip(
    export: &AccountExportData,
    media: &Arc<dyn MediaStore>,
) -> Result<Bytes, CoreError> {
    let mut cursor = Cursor::new(Vec::new());
    {
        let mut zip = ZipWriter::new(&mut cursor);
        let deflated = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);

        let manifest = ExportManifest {
            exported_at: export.exported_at,
            schema_version: 1,
            uid: export.uid.as_str(),
            workspaces: export.workspaces.iter().map(|b| &b.workspace).collect(),
        };
        let manifest_bytes = serde_json::to_vec_pretty(&manifest)
            .map_err(|e| CoreError::internal(format!("Manifest JSON error: {}", e)))?;
        zip.start_file("manifest.json", deflated)
            .map_err(|e| CoreError::internal(format!("ZIP start_file failed: {}", e)))?;
        zip.write_all(&manifest_bytes)
            .map_err(|e| CoreError::internal(format!("ZIP write failed: {}", e)))?;

        for bundle in &export.workspaces {
            let ws_id = &bundle.workspace.id;

            let inv_json = serde_json::to_vec_pretty(&WorkspaceInventoryJson {
                workspace: &bundle.workspace,
                containers: &bundle.containers,
                objects: &bundle.objects,
                tags: &bundle.tags,
            })
            .map_err(|e| CoreError::internal(format!("Inventory JSON error: {}", e)))?;
            zip.start_file(format!("{}/inventory.json", ws_id), deflated)
                .map_err(|e| CoreError::internal(format!("ZIP start_file failed: {}", e)))?;
            zip.write_all(&inv_json)
                .map_err(|e| CoreError::internal(format!("ZIP write failed: {}", e)))?;

            let containers_csv = write_containers_csv(&bundle.containers)?;
            zip.start_file(format!("{}/containers.csv", ws_id), deflated)
                .map_err(|e| CoreError::internal(format!("ZIP start_file failed: {}", e)))?;
            zip.write_all(&containers_csv)
                .map_err(|e| CoreError::internal(format!("ZIP write failed: {}", e)))?;

            let objects_csv = write_objects_csv(&bundle.objects)?;
            zip.start_file(format!("{}/objects.csv", ws_id), deflated)
                .map_err(|e| CoreError::internal(format!("ZIP start_file failed: {}", e)))?;
            zip.write_all(&objects_csv)
                .map_err(|e| CoreError::internal(format!("ZIP write failed: {}", e)))?;

            let tags_csv = write_tags_csv(&bundle.tags)?;
            zip.start_file(format!("{}/tags.csv", ws_id), deflated)
                .map_err(|e| CoreError::internal(format!("ZIP start_file failed: {}", e)))?;
            zip.write_all(&tags_csv)
                .map_err(|e| CoreError::internal(format!("ZIP write failed: {}", e)))?;

            // Write photos for active containers/objects that still have photoRev > 0
            let photo_targets: Vec<&EntityId16> = bundle
                .containers
                .iter()
                .filter(|c| c.deleted_at.is_none() && c.photo_rev > 0)
                .map(|c| &c.id)
                .chain(
                    bundle
                        .objects
                        .iter()
                        .filter(|o| o.deleted_at.is_none() && o.photo_rev > 0)
                        .map(|o| &o.id),
                )
                .collect();

            for item_id in photo_targets {
                match media.get_webp_bytes(ws_id, item_id).await {
                    Ok(Some(data)) => {
                        zip.start_file(format!("{}/photos/{}.webp", ws_id, item_id), stored)
                            .map_err(|e| {
                                CoreError::internal(format!("ZIP start_file failed: {}", e))
                            })?;
                        zip.write_all(&data)
                            .map_err(|e| CoreError::internal(format!("ZIP write failed: {}", e)))?;
                    }
                    Ok(None)
                    | Err(CoreError::NotFound)
                    | Err(CoreError::NotFoundWithMessage { .. }) => {
                        // Photo missing or external redirect not directly readable here.
                    }
                    Err(e) => return Err(e),
                }
            }
        }

        zip.finish()
            .map_err(|e| CoreError::internal(format!("ZIP finish failed: {}", e)))?;
    }

    Ok(Bytes::from(cursor.into_inner()))
}

fn write_containers_csv(containers: &[Container]) -> Result<Vec<u8>, CoreError> {
    let mut wtr = csv::Writer::from_writer(Vec::new());
    wtr.write_record([
        "id",
        "workspaceId",
        "qrToken",
        "shortCode",
        "name",
        "description",
        "parentContainerId",
        "photoRev",
        "createdAt",
        "updatedAt",
        "deletedAt",
    ])
    .map_err(|e| CoreError::internal(format!("CSV error: {}", e)))?;

    for c in containers {
        wtr.write_record([
            c.id.as_str(),
            c.workspace_id.as_str(),
            c.qr_token.as_str(),
            c.short_code.as_str(),
            &c.name,
            c.description.as_deref().unwrap_or(""),
            c.parent_container_id.as_ref().map(|x| x.as_str()).unwrap_or(""),
            &c.photo_rev.to_string(),
            &c.created_at.to_string(),
            &c.updated_at.to_string(),
            &c.deleted_at.map(|d| d.to_string()).unwrap_or_default(),
        ])
        .map_err(|e| CoreError::internal(format!("CSV error: {}", e)))?;
    }
    wtr.into_inner()
        .map_err(|e| CoreError::internal(format!("CSV flush error: {}", e)))
}

fn write_objects_csv(objects: &[ItemObject]) -> Result<Vec<u8>, CoreError> {
    let mut wtr = csv::Writer::from_writer(Vec::new());
    wtr.write_record([
        "id",
        "workspaceId",
        "qrToken",
        "shortCode",
        "name",
        "description",
        "containerId",
        "tagIds",
        "photoRev",
        "createdAt",
        "updatedAt",
        "deletedAt",
    ])
    .map_err(|e| CoreError::internal(format!("CSV error: {}", e)))?;

    for o in objects {
        let tags_joined = o
            .tag_ids
            .iter()
            .map(|t| t.as_str())
            .collect::<Vec<_>>()
            .join(";");
        wtr.write_record([
            o.id.as_str(),
            o.workspace_id.as_str(),
            o.qr_token.as_str(),
            o.short_code.as_str(),
            &o.name,
            o.description.as_deref().unwrap_or(""),
            o.container_id.as_ref().map(|x| x.as_str()).unwrap_or(""),
            &tags_joined,
            &o.photo_rev.to_string(),
            &o.created_at.to_string(),
            &o.updated_at.to_string(),
            &o.deleted_at.map(|d| d.to_string()).unwrap_or_default(),
        ])
        .map_err(|e| CoreError::internal(format!("CSV error: {}", e)))?;
    }
    wtr.into_inner()
        .map_err(|e| CoreError::internal(format!("CSV flush error: {}", e)))
}

fn write_tags_csv(tags: &[Tag]) -> Result<Vec<u8>, CoreError> {
    let mut wtr = csv::Writer::from_writer(Vec::new());
    wtr.write_record([
        "id",
        "workspaceId",
        "name",
        "description",
        "parentTagId",
        "createdAt",
        "updatedAt",
        "deletedAt",
    ])
    .map_err(|e| CoreError::internal(format!("CSV error: {}", e)))?;

    for t in tags {
        wtr.write_record([
            t.id.as_str(),
            t.workspace_id.as_str(),
            &t.name,
            t.description.as_deref().unwrap_or(""),
            t.parent_tag_id.as_ref().map(|x| x.as_str()).unwrap_or(""),
            &t.created_at.to_string(),
            &t.updated_at.to_string(),
            &t.deleted_at.map(|d| d.to_string()).unwrap_or_default(),
        ])
        .map_err(|e| CoreError::internal(format!("CSV error: {}", e)))?;
    }
    wtr.into_inner()
        .map_err(|e| CoreError::internal(format!("CSV flush error: {}", e)))
}
