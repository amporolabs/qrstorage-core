use std::collections::HashSet;
use std::io::{Cursor, Read};
use std::sync::Arc;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use bytes::Bytes;
use http_body_util::BodyExt;
use image::{DynamicImage, GenericImageView, ImageFormat, Rgba, RgbaImage};
use lopdf::Document as PdfDoc;
use serde_json::{json, Value};
use tower::ServiceExt;
use zip::ZipArchive;

use qrstorage_core::export::build_account_export_zip;
use qrstorage_core::ids::{
    b64url_index, entity_id_timestamp_ms, mint_entity_id, mint_qr_token,
    mint_staggered_qr_tokens, qr_token_to_short_label, EntityId16, QrToken6, ShortLabel3,
    UserId, HUMAN32,
};
use qrstorage_core::media::{normalize_photo_webp, prepare_ai_jpeg};
use qrstorage_core::pdf::{encode_qr_matrix, generate_labels_pdf, template_geometry, PdfLabelItem};
use qrstorage_core::test_doubles::{
    InMemoryAuthProvider, InMemoryInventoryStore, InMemoryMediaStore, MockCloudPrintBridge,
    MockVisionAiProvider,
};
use qrstorage_core::{
    build_router, AccountExportData, AppServices, AuthIdentity, AuthMethod, BillingProvider,
    Container, CoreConfig, CoreError, ErrorCode, ItemObject, MediaFetch, MediaStore, PdfMode,
    PdfTemplate, PlanTier, WorkspaceExportBundle, WorkspaceRole, WorkspaceSummary,
};

struct CloudTestContext {
    services: AppServices,
    auth: Arc<InMemoryAuthProvider>,
    store: Arc<InMemoryInventoryStore>,
    media: Arc<InMemoryMediaStore>,
    vision: Arc<MockVisionAiProvider>,
    bridge: Arc<MockCloudPrintBridge>,
}

fn build_cloud_services() -> CloudTestContext {
    let auth = Arc::new(InMemoryAuthProvider::new(vec![
        AuthMethod::Password,
        AuthMethod::Google,
    ]));
    let store = Arc::new(InMemoryInventoryStore::new(PlanTier::Free, true));
    let media = Arc::new(InMemoryMediaStore::new());
    let vision = Arc::new(MockVisionAiProvider::default());
    let bridge = Arc::new(MockCloudPrintBridge::default());

    let services = AppServices {
        config: CoreConfig::default(),
        auth: auth.clone(),
        store: store.clone(),
        media: media.clone(),
        entitlements: store.clone(),
        vision_ai: Some(vision.clone()),
        print_bridge: Some(bridge.clone()),
        workspace_invites: Some(store.clone()),
    };
    CloudTestContext {
        services,
        auth,
        store,
        media,
        vision,
        bridge,
    }
}

fn build_selfhosted_services() -> AppServices {
    let auth = Arc::new(InMemoryAuthProvider::new(vec![AuthMethod::StaticToken]));
    let store = Arc::new(InMemoryInventoryStore::new(PlanTier::Selfhosted, false));
    let media = Arc::new(InMemoryMediaStore::new());
    AppServices {
        config: CoreConfig {
            version: "1.0.0".to_string(),
            qr_base_url: "https://qr.home.arpa".to_string(),
            max_upload_bytes: 10 * 1024 * 1024,
        },
        auth,
        store: store.clone(),
        media,
        entitlements: store,
        vision_ai: None,
        print_bridge: None,
        workspace_invites: None,
    }
}

async fn response_json(resp: axum::response::Response) -> (StatusCode, Value) {
    let status = resp.status();
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let val = serde_json::from_slice(&body).unwrap_or_else(|e| {
        panic!(
            "Expected JSON body (status {}), got {:?}: {}",
            status,
            String::from_utf8_lossy(&body),
            e
        )
    });
    (status, val)
}

fn make_test_png(w: u32, h: u32) -> Vec<u8> {
    let mut img = RgbaImage::new(w, h);
    for y in 0..h {
        for x in 0..w {
            let color = if y < h / 2 {
                Rgba([220, 40, 40, 255])
            } else {
                Rgba([40, 80, 220, 255])
            };
            img.put_pixel(x, y, color);
        }
    }
    let mut buf = Vec::new();
    DynamicImage::ImageRgba8(img)
        .write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
        .unwrap();
    buf
}

/// Constructs a valid JPEG with an APP1 EXIF segment containing `Orientation = 6` (90° CW)
/// and an ASCII GPS/Camera marker string `"GPS_SECRET_COORDS"` to verify full EXIF stripping.
fn make_jpeg_with_exif_orientation_6(w: u32, h: u32) -> Vec<u8> {
    let mut img = RgbaImage::new(w, h);
    for y in 0..h {
        for x in 0..w {
            // Top half bright red, bottom half bright blue
            let color = if y < h / 2 {
                Rgba([255, 0, 0, 255])
            } else {
                Rgba([0, 0, 255, 255])
            };
            img.put_pixel(x, y, color);
        }
    }
    let mut raw_jpg = Vec::new();
    DynamicImage::ImageRgba8(img)
        .to_rgb8()
        .write_to(&mut Cursor::new(&mut raw_jpg), ImageFormat::Jpeg)
        .unwrap();

    // Build TIFF little-endian IFD0 with 2 entries:
    // 1) 0x010F Make = "GPS_SECRET_COORDS\0" (ASCII, 18 bytes)
    // 2) 0x0112 Orientation = 6 (SHORT, 1)
    let mut tiff = Vec::new();
    tiff.extend_from_slice(b"II"); // little-endian
    tiff.extend_from_slice(&42u16.to_le_bytes());
    tiff.extend_from_slice(&8u32.to_le_bytes()); // IFD0 at offset 8
    tiff.extend_from_slice(&2u16.to_le_bytes()); // 2 entries

    let secret = b"GPS_SECRET_COORDS\0";
    let secret_offset = 8u32 + 2 + 2 * 12 + 4; // after IFD0 + next_ifd_offset(4)

    // Entry 1: Make (0x010F), type ASCII (2), count 18
    tiff.extend_from_slice(&0x010Fu16.to_le_bytes());
    tiff.extend_from_slice(&2u16.to_le_bytes());
    tiff.extend_from_slice(&(secret.len() as u32).to_le_bytes());
    tiff.extend_from_slice(&secret_offset.to_le_bytes());

    // Entry 2: Orientation (0x0112), type SHORT (3), count 1, value 6
    tiff.extend_from_slice(&0x0112u16.to_le_bytes());
    tiff.extend_from_slice(&3u16.to_le_bytes());
    tiff.extend_from_slice(&1u32.to_le_bytes());
    tiff.extend_from_slice(&6u16.to_le_bytes());
    tiff.extend_from_slice(&0u16.to_le_bytes());

    tiff.extend_from_slice(&0u32.to_le_bytes()); // next IFD = 0
    tiff.extend_from_slice(secret);

    // APP1 segment: FF E1 <len_be> "Exif\0\0" <tiff>
    let seg_len = (2 + 6 + tiff.len()) as u16;
    let mut out = Vec::new();
    out.extend_from_slice(&raw_jpg[..2]); // SOI FF D8
    out.extend_from_slice(&[0xFF, 0xE1]);
    out.extend_from_slice(&seg_len.to_be_bytes());
    out.extend_from_slice(b"Exif\0\0");
    out.extend_from_slice(&tiff);
    out.extend_from_slice(&raw_jpg[2..]);
    out
}

fn multipart_body(boundary: &str, field_name: &str, filename: &str, data: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(format!("--{}\r\n", boundary).as_bytes());
    body.extend_from_slice(
        format!(
            "Content-Disposition: form-data; name=\"{}\"; filename=\"{}\"\r\n",
            field_name, filename
        )
        .as_bytes(),
    );
    body.extend_from_slice(b"Content-Type: application/octet-stream\r\n\r\n");
    body.extend_from_slice(data);
    body.extend_from_slice(format!("\r\n--{}--\r\n", boundary).as_bytes());
    body
}

#[test]
fn ids_human32_and_exact_test_vectors() {
    assert_eq!(HUMAN32, "23456789ABCDEFGHJKMNPQRSTUVWXYZ#");
    assert_eq!(HUMAN32.len(), 32);
    assert!(!HUMAN32.chars().any(|c| c.is_ascii_lowercase()));
    for forbidden in ['0', 'O', '1', 'I', 'L'] {
        assert!(!HUMAN32.contains(forbidden));
    }

    let vectors = [
        ("AAAAAA", "222"),
        ("aB-_x9", "V3Z"),
        ("k_7mP2", "6#W"),
        ("______", "###"),
    ];
    for (qr_str, expected_short) in vectors {
        let qr = QrToken6::new(qr_str).unwrap();
        let short = qr_token_to_short_label(&qr);
        assert_eq!(short.as_str(), expected_short, "vector failed for {}", qr_str);
    }

    assert_eq!(b64url_index(b'A'), Some(0));
    assert_eq!(b64url_index(b'Z'), Some(25));
    assert_eq!(b64url_index(b'a'), Some(26));
    assert_eq!(b64url_index(b'z'), Some(51));
    assert_eq!(b64url_index(b'0'), Some(52));
    assert_eq!(b64url_index(b'9'), Some(61));
    assert_eq!(b64url_index(b'-'), Some(62));
    assert_eq!(b64url_index(b'_'), Some(63));
    assert_eq!(b64url_index(b'+'), None);
    assert_eq!(b64url_index(b'/'), None);

    for ts in [0u64, 1, 1_767_012_000_000, 0x0000_FFFF_FFFF_FFFF] {
        let id = mint_entity_id(ts);
        assert_eq!(id.len(), 16);
        assert_eq!(entity_id_timestamp_ms(&id), ts);
    }

    assert!(EntityId16::new("short").is_err());
    assert!(EntityId16::new("0123456789ABCDEF!").is_err());
    assert!(QrToken6::new("abc+12").is_err());
    assert!(ShortLabel3::new("O1L").is_err());
    assert!(ShortLabel3::new("v3z").is_err());
    assert_eq!(ShortLabel3::new("V3Z").unwrap().spaced(), "V 3 Z");

    let tok = mint_qr_token();
    assert_eq!(tok.len(), 6);

    let staggered = mint_staggered_qr_tokens(200, &HashSet::new());
    assert_eq!(staggered.len(), 200);
    let unique_tokens: HashSet<_> = staggered.iter().map(|(t, _)| t.clone()).collect();
    let unique_shorts: HashSet<_> = staggered.iter().map(|(_, s)| s.clone()).collect();
    assert_eq!(unique_tokens.len(), 200);
    assert_eq!(unique_shorts.len(), 200);
}

#[test]
fn media_magic_bytes_size_exif_strip_and_orientation() {
    let max_bytes = 10 * 1024 * 1024;

    // Invalid magic bytes
    assert_eq!(
        normalize_photo_webp(b"not an image at all", max_bytes)
            .unwrap_err()
            .code(),
        ErrorCode::UnsupportedMediaType
    );
    assert_eq!(
        normalize_photo_webp(b"%PDF-1.4\n1 0 obj", max_bytes)
            .unwrap_err()
            .code(),
        ErrorCode::UnsupportedMediaType
    );

    // Oversized upload (> max)
    let oversized = vec![0xFFu8; 1024];
    assert_eq!(
        normalize_photo_webp(&oversized, 512).unwrap_err().code(),
        ErrorCode::PayloadTooLarge
    );

    // PNG rectangular -> 800x800 WebP
    let png = make_test_png(1200, 600);
    let webp = normalize_photo_webp(&png, max_bytes).unwrap();
    assert_eq!(&webp[0..4], b"RIFF");
    assert_eq!(&webp[8..12], b"WEBP");
    let decoded_webp = image::load_from_memory(&webp).unwrap();
    assert_eq!(decoded_webp.dimensions(), (800, 800));

    // JPEG with EXIF Orientation 6 (90 deg CW) + secret GPS string
    // Input is 100x200 (top red, bottom blue).
    // After 90 deg CW rotation -> 200x100 where RIGHT side is red, LEFT side is blue!
    // After 1:1 center crop (100x100) + resize 800x800: right side is red, left side is blue.
    let jpg_exif = make_jpeg_with_exif_orientation_6(100, 200);
    assert!(jpg_exif.windows(17).any(|w| w == b"GPS_SECRET_COORDS"));

    let clean_webp = normalize_photo_webp(&jpg_exif, max_bytes).unwrap();
    assert!(!clean_webp.windows(17).any(|w| w == b"GPS_SECRET_COORDS"));
    assert!(!clean_webp.windows(4).any(|w| w == b"Exif"));
    assert!(!clean_webp.windows(4).any(|w| w == b"EXIF"));

    let decoded_clean = image::load_from_memory(&clean_webp).unwrap();
    assert_eq!(decoded_clean.dimensions(), (800, 800));
    let left_px = decoded_clean.get_pixel(100, 400);
    let right_px = decoded_clean.get_pixel(700, 400);
    assert!(left_px[2] > left_px[0], "expected blue on left after 90 CW rotation, got {:?}", left_px);
    assert!(right_px[0] > right_px[2], "expected red on right after 90 CW rotation, got {:?}", right_px);

    // AI JPEG pipeline: aspect-preserved <= 768x768, EXIF stripped
    let ai_jpeg = prepare_ai_jpeg(&jpg_exif, max_bytes).unwrap();
    assert_eq!(&ai_jpeg[0..3], &[0xFF, 0xD8, 0xFF]);
    assert!(!ai_jpeg.windows(17).any(|w| w == b"GPS_SECRET_COORDS"));
    let decoded_ai = image::load_from_memory(&ai_jpeg).unwrap();
    // 100x200 rotated 90 CW -> 200x100 (<= 768, so preserved as 200x100)
    assert_eq!(decoded_ai.dimensions(), (200, 100));

    // Large image downscales preserving aspect ratio
    let big_png = make_test_png(1536, 768);
    let big_ai = prepare_ai_jpeg(&big_png, max_bytes).unwrap();
    let decoded_big_ai = image::load_from_memory(&big_ai).unwrap();
    assert_eq!(decoded_big_ai.dimensions(), (768, 384));
}

#[test]
fn pdf_all_5_templates_and_qr_versions() {
    // QR V2-Q (25x25) for <= 20-byte Cloud URL
    let qr_v2 = encode_qr_matrix("https://q3.lu/aB-_x9").unwrap();
    assert_eq!(qr_v2.width(), 25);

    // Self-hosted longer URL uses ECC-M auto version
    let qr_sh = encode_qr_matrix("https://storage.my-homelab.example.org/aB-_x9").unwrap();
    assert!(qr_sh.width() >= 25);

    let templates = [
        (PdfTemplate::A4Plain, 210.0, 297.0, 21),
        (PdfTemplate::A4L7160, 210.0, 297.0, 21),
        (PdfTemplate::A4L4736, 210.0, 297.0, 48),
        (PdfTemplate::Letter5160, 215.9, 279.4, 30),
        (PdfTemplate::Letter5163, 215.9, 279.4, 10),
    ];

    for (tpl, exp_w_mm, exp_h_mm, exp_cells) in templates {
        let geom = template_geometry(tpl);
        assert_eq!(geom.cells_per_page(), exp_cells);
        assert!((geom.page_width_mm - exp_w_mm).abs() < 0.01);
        assert!((geom.page_height_mm - exp_h_mm).abs() < 0.01);

        let items = vec![
            PdfLabelItem {
                qr_url: "https://q3.lu/aB-_x9".to_string(),
                short_code: ShortLabel3::new("V3Z").unwrap(),
                name: Some("Winter Camping Gear Bin".to_string()),
            },
            PdfLabelItem {
                qr_url: "https://q3.lu/k_7mP2".to_string(),
                short_code: ShortLabel3::new("6#W").unwrap(),
                name: Some("Makita 18V Brushless Drill".to_string()),
            },
        ];

        // Start on the last cell of page 1 -> forces pagination onto page 2!
        let pdf_bytes = generate_labels_pdf(tpl, PdfMode::Items, &items, (exp_cells - 1) as u16)
            .expect("pdf generation failed");
        assert!(pdf_bytes.starts_with(b"%PDF-"));

        let doc = PdfDoc::load_mem(&pdf_bytes).expect("lopdf should parse generated PDF");
        assert_eq!(doc.get_pages().len(), 2, "expected 2 pages for {:?}", tpl);

        // Blank claimable mode
        let blank_items = vec![PdfLabelItem {
            qr_url: "https://q3.lu/AAAAAA".to_string(),
            short_code: ShortLabel3::new("222").unwrap(),
            name: None,
        }];
        let blank_pdf = generate_labels_pdf(tpl, PdfMode::BlankClaimable, &blank_items, 0).unwrap();
        let blank_doc = PdfDoc::load_mem(&blank_pdf).unwrap();
        assert_eq!(blank_doc.get_pages().len(), 1);
    }
}

#[tokio::test]
async fn router_full_api_rbac_idempotency_media_pdf_and_export() {
    let CloudTestContext {
        services,
        auth,
        store,
        media,
        vision,
        bridge,
    } = build_cloud_services();
    let app = build_router(services);

    // 1. Health check (public)
    let (st, health) = response_json(
        app.clone()
            .oneshot(Request::get("/v1/health").body(Body::empty()).unwrap())
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(health["status"], "ok");
    assert_eq!(health["capabilities"]["aiDescribe"], true);
    assert_eq!(health["capabilities"]["inAppBilling"], true);

    // Non-GET/POST verb rejected with canonical JSON error
    let (st, err) = response_json(
        app.clone()
            .oneshot(Request::put("/v1/health").body(Body::empty()).unwrap())
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(err["error"]["code"], "INVALID_REQUEST");

    // 2. Register Owner + Login + Refresh
    let (st, reg_json) = response_json(
        app.clone()
            .oneshot(
                Request::post("/v1/auth/register")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "email": "owner@example.com",
                            "password": "supersecretpassword",
                            "displayName": "Owner Jane"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let _initial_owner_token = reg_json["accessToken"].as_str().unwrap().to_string();
    let owner_refresh = reg_json["refreshToken"].as_str().unwrap().to_string();
    let ws_id = EntityId16::new(reg_json["user"]["defaultWorkspaceId"].as_str().unwrap()).unwrap();

    // Duplicate email -> 409 CONFLICT
    let (st, dup_err) = response_json(
        app.clone()
            .oneshot(
                Request::post("/v1/auth/register")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({ "email": "owner@example.com", "password": "supersecretpassword" })
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(dup_err["error"]["code"], "CONFLICT");

    // Bad login -> 401 UNAUTHENTICATED
    let (st, _) = response_json(
        app.clone()
            .oneshot(
                Request::post("/v1/auth/login")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({ "email": "owner@example.com", "password": "wrongpassword" })
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // Refresh
    let (st, ref_json) = response_json(
        app.clone()
            .oneshot(
                Request::post("/v1/auth/refresh")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(json!({ "refreshToken": owner_refresh }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let owner_token = ref_json["accessToken"].as_str().unwrap().to_string();

    // 3. Create Container with client-minted EntityId16 + natural idempotent retry
    let root_id = mint_entity_id(1_767_012_000_000);
    let create_req = json!({
        "id": root_id.as_str(),
        "qrToken": "aB-_x9",
        "name": "Garage Shelf",
        "description": "Heavy tools"
    });
    let (st, c1) = response_json(
        app.clone()
            .oneshot(
                Request::post(format!("/v1/workspaces/{}/containers", ws_id))
                    .header(header::AUTHORIZATION, format!("Bearer {}", owner_token))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(create_req.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    assert_eq!(c1["shortCode"], "V3Z");

    // Retry same EntityId16 -> 200 OK with identical container
    let (st, c1_retry) = response_json(
        app.clone()
            .oneshot(
                Request::post(format!("/v1/workspaces/{}/containers", ws_id))
                    .header(header::AUTHORIZATION, format!("Bearer {}", owner_token))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(create_req.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(c1, c1_retry);

    // Child container
    let child_id = mint_entity_id(1_767_012_001_000);
    let (st, _) = response_json(
        app.clone()
            .oneshot(
                Request::post(format!("/v1/workspaces/{}/containers", ws_id))
                    .header(header::AUTHORIZATION, format!("Bearer {}", owner_token))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "id": child_id.as_str(),
                            "name": "Bin A",
                            "parentContainerId": root_id.as_str()
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);

    // Cycle check: root cannot have child as parent -> 422 VALIDATION_FAILED
    let (st, cyc_err) = response_json(
        app.clone()
            .oneshot(
                Request::post(format!("/v1/workspaces/{}/containers/{}/update", ws_id, root_id))
                    .header(header::AUTHORIZATION, format!("Bearer {}", owner_token))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "name": "Garage Shelf",
                            "description": null,
                            "parentContainerId": child_id.as_str()
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(cyc_err["error"]["code"], "VALIDATION_FAILED");

    // Create Tag + Object inside Bin A
    let (st, tag_json) = response_json(
        app.clone()
            .oneshot(
                Request::post(format!("/v1/workspaces/{}/tags", ws_id))
                    .header(header::AUTHORIZATION, format!("Bearer {}", owner_token))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(json!({ "name": "Power Tools" }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let tag_id = tag_json["id"].as_str().unwrap().to_string();

    let obj_id = mint_entity_id(1_767_012_002_000);
    let (st, obj_json) = response_json(
        app.clone()
            .oneshot(
                Request::post(format!("/v1/workspaces/{}/objects", ws_id))
                    .header(header::AUTHORIZATION, format!("Bearer {}", owner_token))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "id": obj_id.as_str(),
                            "qrToken": "k_7mP2",
                            "name": "Makita Drill",
                            "description": "18V cordless",
                            "containerId": child_id.as_str(),
                            "tagIds": [tag_id]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    assert_eq!(obj_json["shortCode"], "6#W");

    // 4. Upload Photo (PNG -> 800x800 WebP) and download it
    let png = make_test_png(1000, 500);
    let boundary = "----QRStorageTestBoundary";
    let mp = multipart_body(boundary, "file", "photo.png", &png);
    let (st, media_receipt) = response_json(
        app.clone()
            .oneshot(
                Request::post(format!("/v1/workspaces/{}/media/{}", ws_id, obj_id))
                    .header(header::AUTHORIZATION, format!("Bearer {}", owner_token))
                    .header(
                        header::CONTENT_TYPE,
                        format!("multipart/form-data; boundary={}", boundary),
                    )
                    .body(Body::from(mp))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(media_receipt["photoRev"], 1);

    let media_get = app
        .clone()
        .oneshot(
            Request::get(format!("/v1/workspaces/{}/media/{}?rev=1", ws_id, obj_id))
                .header(header::AUTHORIZATION, format!("Bearer {}", owner_token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(media_get.status(), StatusCode::OK);
    assert_eq!(
        media_get.headers().get(header::CONTENT_TYPE).unwrap(),
        "image/webp"
    );
    let downloaded_webp = media_get.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&downloaded_webp[0..4], b"RIFF");

    // Upload non-image -> 415 UNSUPPORTED_MEDIA_TYPE
    let bad_mp = multipart_body(boundary, "file", "evil.jpg", b"not-a-jpeg-file");
    let (st, bad_media_err) = response_json(
        app.clone()
            .oneshot(
                Request::post(format!("/v1/workspaces/{}/media/{}", ws_id, obj_id))
                    .header(header::AUTHORIZATION, format!("Bearer {}", owner_token))
                    .header(
                        header::CONTENT_TYPE,
                        format!("multipart/form-data; boundary={}", boundary),
                    )
                    .body(Body::from(bad_mp))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert_eq!(bad_media_err["error"]["code"], "UNSUPPORTED_MEDIA_TYPE");

    // 5. AI Describe
    let jpg_exif = make_jpeg_with_exif_orientation_6(200, 100);
    let ai_mp = multipart_body(boundary, "file", "snap.jpg", &jpg_exif);
    let (st, ai_json) = response_json(
        app.clone()
            .oneshot(
                Request::post(format!("/v1/workspaces/{}/ai/describe", ws_id))
                    .header(header::AUTHORIZATION, format!("Bearer {}", owner_token))
                    .header(
                        header::CONTENT_TYPE,
                        format!("multipart/form-data; boundary={}", boundary),
                    )
                    .body(Body::from(ai_mp))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(ai_json["suggestion"]["name"], "Cordless Drill");
    assert_eq!(ai_json["aiUsedMonth"], 1);
    assert_eq!(ai_json["aiLimitMonth"], 50);
    let sent_to_ai = vision.last_jpeg.read().await.clone().unwrap();
    assert!(!sent_to_ai.windows(17).any(|w| w == b"GPS_SECRET_COORDS"));

    // 6. RBAC: Invite a Viewer and verify viewer rules
    let (st, inv_json) = response_json(
        app.clone()
            .oneshot(
                Request::post(format!("/v1/workspaces/{}/invites", ws_id))
                    .header(header::AUTHORIZATION, format!("Bearer {}", owner_token))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(json!({ "role": "viewer" }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let inv_token = inv_json["inviteToken"].as_str().unwrap().to_string();
    assert!(inv_json["inviteUrl"]
        .as_str()
        .unwrap()
        .starts_with("https://qr-storage.net/invite/"));

    // Upgrade workspace to Pro so member_limit >= 5
    store.set_workspace_plan(&ws_id, PlanTier::Pro).await;

    let viewer_uid = UserId::new("viewer_user_1").unwrap();
    let viewer_tok = "viewer_token_1";
    auth.seed_token(
        viewer_tok,
        AuthIdentity {
            uid: viewer_uid.clone(),
            email: Some("viewer@example.com".to_string()),
            display_name: Some("Viewer".to_string()),
        },
    )
    .await;

    let (st, _) = response_json(
        app.clone()
            .oneshot(
                Request::post(format!("/v1/invites/{}/accept", inv_token))
                    .header(header::AUTHORIZATION, format!("Bearer {}", viewer_tok))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // Viewer CAN read /v1/sync and generate mode="items" PDF
    let (st, sync_json) = response_json(
        app.clone()
            .oneshot(
                Request::get(format!("/v1/sync?workspaceId={}", ws_id))
                    .header(header::AUTHORIZATION, format!("Bearer {}", viewer_tok))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(sync_json["containers"].as_array().unwrap().len(), 2);

    let viewer_pdf = app
        .clone()
        .oneshot(
            Request::post(format!("/v1/workspaces/{}/labels/pdf", ws_id))
                .header(header::AUTHORIZATION, format!("Bearer {}", viewer_tok))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "template": "a4_l7160",
                        "mode": "items",
                        "itemIds": [obj_id.as_str()],
                        "startCell": 2
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(viewer_pdf.status(), StatusCode::OK);
    assert_eq!(
        viewer_pdf.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/pdf"
    );

    // Viewer FORBIDDEN on mode="blank_claimable" and mutations
    let (st, forb) = response_json(
        app.clone()
            .oneshot(
                Request::post(format!("/v1/workspaces/{}/labels/pdf", ws_id))
                    .header(header::AUTHORIZATION, format!("Bearer {}", viewer_tok))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "template": "a4_l7160",
                            "mode": "blank_claimable",
                            "blankCount": 5
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(forb["error"]["code"], "FORBIDDEN");

    let (st, _) = response_json(
        app.clone()
            .oneshot(
                Request::post(format!("/v1/workspaces/{}/objects", ws_id))
                    .header(header::AUTHORIZATION, format!("Bearer {}", viewer_tok))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(json!({ "name": "Nope" }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // 7. Editor/Owner mints blank claimable PDF -> X-QrStorage-Batch-Id header present
    let blank_pdf = app
        .clone()
        .oneshot(
            Request::post(format!("/v1/workspaces/{}/labels/pdf", ws_id))
                .header(header::AUTHORIZATION, format!("Bearer {}", owner_token))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "template": "letter_5160",
                        "mode": "blank_claimable",
                        "blankCount": 4,
                        "startCell": 1
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(blank_pdf.status(), StatusCode::OK);
    assert!(blank_pdf.headers().contains_key("x-qrstorage-batch-id"));

    // 8. QR Lookup: zero-leakage cross-tenant 404 + rate limit 429
    let outsider_tok = "outsider_token";
    auth.seed_token(
        outsider_tok,
        AuthIdentity {
            uid: UserId::new("outsider_uid").unwrap(),
            email: Some("outsider@example.com".to_string()),
            display_name: None,
        },
    )
    .await;

    let (st, not_found_cross) = response_json(
        app.clone()
            .oneshot(
                Request::get("/v1/qr/aB-_x9")
                    .header(header::AUTHORIZATION, format!("Bearer {}", outsider_tok))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    assert_eq!(not_found_cross["error"]["code"], "NOT_FOUND");

    // Unknown token -> identical 404
    let (st, not_found_unknown) = response_json(
        app.clone()
            .oneshot(
                Request::get("/v1/qr/zzzzzz")
                    .header(header::AUTHORIZATION, format!("Bearer {}", outsider_tok))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    assert_eq!(not_found_cross, not_found_unknown);

    // Rate-limit: 60 req/min on /v1/qr/{qrToken}
    for _ in 0..60 {
        let resp = app
            .clone()
            .oneshot(
                Request::get("/v1/qr/aB-_x9")
                    .header(header::AUTHORIZATION, format!("Bearer {}", owner_token))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }
    let rl_resp = app
        .clone()
        .oneshot(
            Request::get("/v1/qr/aB-_x9")
                .header(header::AUTHORIZATION, format!("Bearer {}", owner_token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(rl_resp.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(rl_resp.headers().contains_key(header::RETRY_AFTER));
    let (_, rl_json) = response_json(rl_resp).await;
    assert_eq!(rl_json["error"]["code"], "RATE_LIMITED");
    assert_eq!(rl_json["error"]["retryable"], true);

    // 9. Claim sticker (create_new + bind_existing)
    let (st, claim_new) = response_json(
        app.clone()
            .oneshot(
                Request::post(format!("/v1/workspaces/{}/stickers/claim", ws_id))
                    .header(header::AUTHORIZATION, format!("Bearer {}", owner_token))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "qrToken": "X9_b2Q",
                            "mode": "create_new",
                            "targetType": "object",
                            "name": "Winter Boots",
                            "parentId": root_id.as_str()
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    assert_eq!(claim_new["sticker"]["status"], "claimed");
    assert_eq!(claim_new["object"]["shortCode"], "SY#");

    // 9b. Bind existing sticker to obj_id + idempotent retry + conflict on different target
    let (st, bind_res) = response_json(
        app.clone()
            .oneshot(
                Request::post(format!("/v1/workspaces/{}/stickers/claim", ws_id))
                    .header(header::AUTHORIZATION, format!("Bearer {}", owner_token))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "qrToken": "aB-_x0",
                            "mode": "bind_existing",
                            "targetType": "object",
                            "targetId": obj_id.as_str()
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(bind_res["object"]["shortCode"], "V3Z");

    // Idempotent retry on bind_existing
    let (st, _) = response_json(
        app.clone()
            .oneshot(
                Request::post(format!("/v1/workspaces/{}/stickers/claim", ws_id))
                    .header(header::AUTHORIZATION, format!("Bearer {}", owner_token))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "qrToken": "aB-_x0",
                            "mode": "bind_existing",
                            "targetType": "object",
                            "targetId": obj_id.as_str()
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // Conflict when claiming already-claimed sticker for a different target
    let (st, conflict_claim) = response_json(
        app.clone()
            .oneshot(
                Request::post(format!("/v1/workspaces/{}/stickers/claim", ws_id))
                    .header(header::AUTHORIZATION, format!("Bearer {}", owner_token))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "qrToken": "aB-_x0",
                            "mode": "bind_existing",
                            "targetType": "container",
                            "targetId": root_id.as_str()
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(conflict_claim["error"]["code"], "CONFLICT");

    // 9c. Full-resource update on object & tag, plus account update & bridge pair
    let (st, upd_obj) = response_json(
        app.clone()
            .oneshot(
                Request::post(format!("/v1/workspaces/{}/objects/{}/update", ws_id, obj_id))
                    .header(header::AUTHORIZATION, format!("Bearer {}", owner_token))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "name": "Makita Brushless Drill",
                            "description": null,
                            "containerId": child_id.as_str(),
                            "tagIds": [tag_id]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(upd_obj["name"], "Makita Brushless Drill");
    assert!(upd_obj["description"].is_null());

    let (st, upd_acc) = response_json(
        app.clone()
            .oneshot(
                Request::post("/v1/account/update")
                    .header(header::AUTHORIZATION, format!("Bearer {}", owner_token))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(json!({ "displayName": "Jane Doe" }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(upd_acc["displayName"], "Jane Doe");

    let (st, pair_ok) = response_json(
        app.clone()
            .oneshot(
                Request::post(format!("/v1/workspaces/{}/bridge/pair", ws_id))
                    .header(header::AUTHORIZATION, format!("Bearer {}", owner_token))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({ "pairingCode": "K7M9-P2X4", "deviceName": "Garage QL-700" })
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(pair_ok["deviceName"], "Garage QL-700");

    // Viewer can remove self, but cannot remove others
    let (st, _) = response_json(
        app.clone()
            .oneshot(
                Request::post(format!(
                    "/v1/workspaces/{}/members/{}/remove",
                    ws_id, viewer_uid
                ))
                .header(header::AUTHORIZATION, format!("Bearer {}", viewer_tok))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // 10. Print bridge dispatch + offline 503
    let (st, print_ok) = response_json(
        app.clone()
            .oneshot(
                Request::post(format!("/v1/workspaces/{}/print", ws_id))
                    .header(header::AUTHORIZATION, format!("Bearer {}", owner_token))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "itemId": obj_id.as_str(),
                            "labelSize": "62",
                            "labelLayout": "medium"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(print_ok["status"], "printed");
    assert_eq!(bridge.dispatched_jobs.read().await.len(), 1);

    *bridge.online.write().await = false;
    let (st, print_off) = response_json(
        app.clone()
            .oneshot(
                Request::post(format!("/v1/workspaces/{}/print", ws_id))
                    .header(header::AUTHORIZATION, format!("Bearer {}", owner_token))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "itemId": obj_id.as_str(),
                            "labelSize": "62",
                            "labelLayout": "medium"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(print_off["error"]["code"], "PRINTER_OFFLINE");

    // 11. Export ZIP via HTTP endpoint (before deleting objects/photos)
    let export_resp = app
        .clone()
        .oneshot(
            Request::get("/v1/account/export")
                .header(header::AUTHORIZATION, format!("Bearer {}", owner_token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(export_resp.status(), StatusCode::OK);
    assert_eq!(
        export_resp.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/zip"
    );
    let zip_bytes = export_resp.into_body().collect().await.unwrap().to_bytes();
    let mut archive = ZipArchive::new(Cursor::new(zip_bytes)).unwrap();
    let file_names: Vec<String> = (0..archive.len())
        .map(|i| archive.by_index(i).unwrap().name().to_string())
        .collect();
    assert!(file_names.contains(&"manifest.json".to_string()));
    assert!(file_names.contains(&format!("{}/inventory.json", ws_id)));
    assert!(file_names.contains(&format!("{}/containers.csv", ws_id)));
    assert!(file_names.contains(&format!("{}/objects.csv", ws_id)));
    assert!(file_names.contains(&format!("{}/tags.csv", ws_id)));
    assert!(file_names.contains(&format!("{}/photos/{}.webp", ws_id, obj_id)));

    let mut inv_str = String::new();
    archive
        .by_name(&format!("{}/inventory.json", ws_id))
        .unwrap()
        .read_to_string(&mut inv_str)
        .unwrap();
    let inv_val: Value = serde_json::from_str(&inv_str).unwrap();
    assert_eq!(inv_val["workspace"]["id"], ws_id.as_str());

    // 12. Soft delete parent container `child_id` -> object `obj_id` reparented to `root_id`
    let (st, _) = response_json(
        app.clone()
            .oneshot(
                Request::post(format!("/v1/workspaces/{}/containers/{}/delete", ws_id, child_id))
                    .header(header::AUTHORIZATION, format!("Bearer {}", owner_token))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (_, sync_after_del) = response_json(
        app.clone()
            .oneshot(
                Request::get(format!("/v1/sync?workspaceId={}", ws_id))
                    .header(header::AUTHORIZATION, format!("Bearer {}", owner_token))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    let objs = sync_after_del["objects"].as_array().unwrap();
    let makita = objs.iter().find(|o| o["id"] == obj_id.as_str()).unwrap();
    assert_eq!(makita["containerId"], root_id.as_str());

    // Delete object -> photo purged from MediaStore
    let (st, _) = response_json(
        app.clone()
            .oneshot(
                Request::post(format!("/v1/workspaces/{}/objects/{}/delete", ws_id, obj_id))
                    .header(header::AUTHORIZATION, format!("Bearer {}", owner_token))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(media.get_webp(&ws_id, &obj_id, 1).await.is_err());

    // 13. Multi-workspace Team check: Pro owner cannot create 2nd workspace (403 LIMIT_REACHED)
    let (st, ws_limit_err) = response_json(
        app.clone()
            .oneshot(
                Request::post("/v1/workspaces")
                    .header(header::AUTHORIZATION, format!("Bearer {}", owner_token))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(json!({ "name": "Second WS" }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(ws_limit_err["error"]["code"], "LIMIT_REACHED");

    store.set_workspace_plan(&ws_id, PlanTier::Team).await;
    let (st, ws2) = response_json(
        app.clone()
            .oneshot(
                Request::post("/v1/workspaces")
                    .header(header::AUTHORIZATION, format!("Bearer {}", owner_token))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(json!({ "name": "Second WS" }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    assert_eq!(ws2["name"], "Second WS");

    // 14. Account delete cascade
    let (st, del_acc) = response_json(
        app.clone()
            .oneshot(
                Request::post("/v1/account/delete")
                    .header(header::AUTHORIZATION, format!("Bearer {}", owner_token))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({ "confirm": "DELETE_MY_ACCOUNT" }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(del_acc["deleted"], true);

    // Subsequent request with old owner token is 401
    let (st, _) = response_json(
        app.clone()
            .oneshot(
                Request::get("/v1/me")
                    .header(header::AUTHORIZATION, format!("Bearer {}", owner_token))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn selfhosted_router_unmounts_tier2_routes_and_advertises_capabilities() {
    let services = build_selfhosted_services();
    let app = build_router(services);

    let (st, health) = response_json(
        app.clone()
            .oneshot(Request::get("/v1/health").body(Body::empty()).unwrap())
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(health["capabilities"]["aiDescribe"], false);
    assert_eq!(health["capabilities"]["sharedWorkspaces"], false);
    assert_eq!(health["capabilities"]["multiWorkspace"], false);
    assert_eq!(health["capabilities"]["cloudPrintBridge"], false);
    assert_eq!(health["capabilities"]["lanPrintBridge"], true);
    assert_eq!(health["capabilities"]["inAppBilling"], false);
    assert_eq!(health["capabilities"]["authMethods"], json!(["staticToken"]));

    // Tier-2 routes must return 404 NOT_FOUND
    for (method, path) in [
        (Method::POST, "/v1/workspaces"),
        (Method::POST, "/v1/workspaces/AAAAAAAAAAAAAAAA/ai/describe"),
        (Method::POST, "/v1/workspaces/AAAAAAAAAAAAAAAA/bridge/pair"),
        (Method::POST, "/v1/workspaces/AAAAAAAAAAAAAAAA/print"),
        (Method::GET, "/v1/bridge/ws"),
        (Method::POST, "/v1/auth/login"),
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "expected 404 on {}", path);
    }

    // Export helper direct call sanity
    let media: Arc<dyn MediaStore> = Arc::new(InMemoryMediaStore::new());
    let export_data = qrstorage_core::AccountExportData {
        uid: UserId::new("u1").unwrap(),
        exported_at: 1767012000000,
        workspaces: vec![],
    };
    let zip = build_account_export_zip(&export_data, &media).await.unwrap();
    assert!(zip.starts_with(b"PK"));
    let _ = CoreError::NotFound;
}

#[tokio::test]
async fn item_limit_sync_pagination_tag_delete_and_google_auth() {
    let CloudTestContext {
        services,
        store,
        ..
    } = build_cloud_services();
    let app = build_router(services);

    // Google login
    let (st, g_json) = response_json(
        app.clone()
            .oneshot(
                Request::post("/v1/auth/google")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({ "googleIdToken": "valid_google_alice" }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let token = g_json["accessToken"].as_str().unwrap().to_string();
    let ws_id = EntityId16::new(g_json["user"]["defaultWorkspaceId"].as_str().unwrap()).unwrap();

    // Create 100 items on Free tier -> 101st hits 403 LIMIT_REACHED
    for i in 0..100 {
        let (st, _) = response_json(
            app.clone()
                .oneshot(
                    Request::post(format!("/v1/workspaces/{}/objects", ws_id))
                        .header(header::AUTHORIZATION, format!("Bearer {}", token))
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(json!({ "name": format!("Item {}", i) }).to_string()))
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED);
    }

    let (st, limit_err) = response_json(
        app.clone()
            .oneshot(
                Request::post(format!("/v1/workspaces/{}/objects", ws_id))
                    .header(header::AUTHORIZATION, format!("Bearer {}", token))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(json!({ "name": "Item 101" }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(limit_err["error"]["code"], "LIMIT_REACHED");

    // Create tag, rename it, assign to a new object after upgrade, then delete tag
    store.set_workspace_plan(&ws_id, PlanTier::Pro).await;
    let (st, t1) = response_json(
        app.clone()
            .oneshot(
                Request::post(format!("/v1/workspaces/{}/tags", ws_id))
                    .header(header::AUTHORIZATION, format!("Bearer {}", token))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(json!({ "name": "Tools" }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let t1_id = t1["id"].as_str().unwrap().to_string();

    let (st, t1_upd) = response_json(
        app.clone()
            .oneshot(
                Request::post(format!("/v1/workspaces/{}/tags/{}/update", ws_id, t1_id))
                    .header(header::AUTHORIZATION, format!("Bearer {}", token))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({ "name": "Hand Tools", "description": "Wrenches", "parentTagId": null })
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(t1_upd["name"], "Hand Tools");

    let (st, o101) = response_json(
        app.clone()
            .oneshot(
                Request::post(format!("/v1/workspaces/{}/objects", ws_id))
                    .header(header::AUTHORIZATION, format!("Bearer {}", token))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({ "name": "Wrench", "tagIds": [t1_id] }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let o101_id = o101["id"].as_str().unwrap().to_string();

    // Delete tag -> removes from Wrench's tagIds
    let (st, _) = response_json(
        app.clone()
            .oneshot(
                Request::post(format!("/v1/workspaces/{}/tags/{}/delete", ws_id, t1_id))
                    .header(header::AUTHORIZATION, format!("Bearer {}", token))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // Sync pagination: limit=50 -> hasMore = true
    let (st, page1) = response_json(
        app.clone()
            .oneshot(
                Request::get(format!("/v1/sync?workspaceId={}&since=0&limit=50", ws_id))
                    .header(header::AUTHORIZATION, format!("Bearer {}", token))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(page1["hasMore"], true);
    assert_eq!(page1["objects"].as_array().unwrap().len(), 50);

    // Delta sync since=1 includes tombstones (deleted tag) and untagged Wrench
    let (st, delta) = response_json(
        app.clone()
            .oneshot(
                Request::get(format!("/v1/sync?workspaceId={}&since=1&limit=500", ws_id))
                    .header(header::AUTHORIZATION, format!("Bearer {}", token))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(delta["hasMore"], false);
    let wrench = delta["objects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["id"] == o101_id.as_str())
        .unwrap();
    assert_eq!(wrench["tagIds"].as_array().unwrap().len(), 0);
    let del_tag = delta["tags"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == t1_id.as_str())
        .unwrap();
    assert!(del_tag["deletedAt"].is_u64());
}

#[tokio::test]
async fn claim_sticker_create_new_accepts_null_and_omitted_tag_ids() {
    let CloudTestContext {
        services,
        auth,
        ..
    } = build_cloud_services();
    let app = build_router(services);

    let uid = UserId::new("claim_null_tags_user").unwrap();
    let token = "claim_null_tags_token";
    auth.seed_token(
        token,
        AuthIdentity {
            uid,
            email: Some("claim@example.com".to_string()),
            display_name: Some("Claim User".to_string()),
        },
    )
    .await;

    let (st, me) = response_json(
        app.clone()
            .oneshot(
                Request::get("/v1/me")
                    .header(header::AUTHORIZATION, format!("Bearer {}", token))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let ws_id = me["user"]["defaultWorkspaceId"].as_str().unwrap().to_string();

    // "tagIds": null on create_new + container must succeed cleanly (not 422)
    let (st, claim_container) = response_json(
        app.clone()
            .oneshot(
                Request::post(format!("/v1/workspaces/{}/stickers/claim", ws_id))
                    .header(header::AUTHORIZATION, format!("Bearer {}", token))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "qrToken": "B2_c3R",
                            "mode": "create_new",
                            "targetType": "container",
                            "name": "Basement Shelf",
                            "description": null,
                            "parentId": null,
                            "tagIds": null
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    assert_eq!(claim_container["sticker"]["status"], "claimed");
    assert_eq!(claim_container["targetType"], "container");
    assert_eq!(claim_container["container"]["name"], "Basement Shelf");

    // "tagIds": null on create_new + object must also deserialize to []
    let (st, claim_obj_null) = response_json(
        app.clone()
            .oneshot(
                Request::post(format!("/v1/workspaces/{}/stickers/claim", ws_id))
                    .header(header::AUTHORIZATION, format!("Bearer {}", token))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "qrToken": "C3_d4S",
                            "mode": "create_new",
                            "targetType": "object",
                            "name": "Spare Cables",
                            "tagIds": null
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    assert_eq!(claim_obj_null["object"]["name"], "Spare Cables");
    assert_eq!(claim_obj_null["object"]["tagIds"], json!([]));

    // Omitted tagIds on create_new + container also succeeds
    let (st, claim_omitted) = response_json(
        app.clone()
            .oneshot(
                Request::post(format!("/v1/workspaces/{}/stickers/claim", ws_id))
                    .header(header::AUTHORIZATION, format!("Bearer {}", token))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "qrToken": "D4_e5T",
                            "mode": "create_new",
                            "targetType": "container",
                            "name": "Attic Tote"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    assert_eq!(claim_omitted["container"]["name"], "Attic Tote");
}

struct RedirectOverrideMediaStore {
    inner: InMemoryMediaStore,
}

#[async_trait]
impl MediaStore for RedirectOverrideMediaStore {
    async fn put_webp(
        &self,
        ws_id: &EntityId16,
        item_id: &EntityId16,
        bytes: Bytes,
    ) -> Result<(), CoreError> {
        self.inner.put_webp(ws_id, item_id, bytes).await
    }

    async fn get_webp(
        &self,
        _ws_id: &EntityId16,
        _item_id: &EntityId16,
        _photo_rev: u32,
    ) -> Result<MediaFetch, CoreError> {
        Ok(MediaFetch::RedirectUrl {
            url: "https://cdn.example.com/presigned.webp".to_string(),
        })
    }

    async fn get_webp_bytes(
        &self,
        ws_id: &EntityId16,
        item_id: &EntityId16,
    ) -> Result<Option<Vec<u8>>, CoreError> {
        self.inner.get_webp_bytes(ws_id, item_id).await
    }

    async fn delete_webp(&self, ws_id: &EntityId16, item_id: &EntityId16) -> Result<(), CoreError> {
        self.inner.delete_webp(ws_id, item_id).await
    }

    async fn delete_workspace_prefix(&self, ws_id: &EntityId16) -> Result<(), CoreError> {
        self.inner.delete_workspace_prefix(ws_id).await
    }
}

struct RedirectDefaultMediaStore;

#[async_trait]
impl MediaStore for RedirectDefaultMediaStore {
    async fn put_webp(
        &self,
        _ws_id: &EntityId16,
        _item_id: &EntityId16,
        _bytes: Bytes,
    ) -> Result<(), CoreError> {
        Ok(())
    }

    async fn get_webp(
        &self,
        _ws_id: &EntityId16,
        _item_id: &EntityId16,
        _photo_rev: u32,
    ) -> Result<MediaFetch, CoreError> {
        Ok(MediaFetch::RedirectUrl {
            url: "https://cdn.example.com/presigned.webp".to_string(),
        })
    }

    async fn delete_webp(&self, _ws_id: &EntityId16, _item_id: &EntityId16) -> Result<(), CoreError> {
        Ok(())
    }

    async fn delete_workspace_prefix(&self, _ws_id: &EntityId16) -> Result<(), CoreError> {
        Ok(())
    }
}

#[tokio::test]
async fn export_zip_uses_get_webp_bytes_when_get_webp_returns_redirect_url() {
    let ws_id = mint_entity_id(1_767_012_000_000);
    let container_id = mint_entity_id(1_767_012_000_001);
    let object_id = mint_entity_id(1_767_012_000_002);

    let container_webp = b"RIFF\x10\x00\x00\x00WEBPcontainer".to_vec();
    let object_webp = b"RIFF\x10\x00\x00\x00WEBPobject".to_vec();

    let store_with_override = Arc::new(RedirectOverrideMediaStore {
        inner: InMemoryMediaStore::new(),
    });
    store_with_override
        .put_webp(&ws_id, &container_id, Bytes::from(container_webp.clone()))
        .await
        .unwrap();
    store_with_override
        .put_webp(&ws_id, &object_id, Bytes::from(object_webp.clone()))
        .await
        .unwrap();

    // Confirm get_webp itself returns RedirectUrl
    assert!(matches!(
        store_with_override.get_webp(&ws_id, &object_id, 1).await.unwrap(),
        MediaFetch::RedirectUrl { .. }
    ));

    let export_data = AccountExportData {
        uid: UserId::new("export_redirect_uid").unwrap(),
        exported_at: 1_767_012_000_100,
        workspaces: vec![WorkspaceExportBundle {
            workspace: WorkspaceSummary {
                id: ws_id.clone(),
                name: "Cloud WS".to_string(),
                role: WorkspaceRole::Owner,
                plan: PlanTier::Pro,
                billing_provider: BillingProvider::Stripe,
                current_period_end: None,
                cancel_at_period_end: false,
                item_count: 2,
                item_limit: None,
                bonus_slots: 0,
                member_count: 1,
                member_limit: 5,
                ai_used_month: 0,
                ai_limit_month: 500,
                updated_at: 1_767_012_000_050,
            },
            containers: vec![Container {
                id: container_id.clone(),
                workspace_id: ws_id.clone(),
                qr_token: QrToken6::new("aB-_x9").unwrap(),
                short_code: ShortLabel3::new("V3Z").unwrap(),
                name: "Shelf".to_string(),
                description: None,
                parent_container_id: None,
                photo_rev: 1,
                created_at: 1_767_012_000_010,
                updated_at: 1_767_012_000_020,
                deleted_at: None,
            }],
            objects: vec![ItemObject {
                id: object_id.clone(),
                workspace_id: ws_id.clone(),
                qr_token: QrToken6::new("k_7mP2").unwrap(),
                short_code: ShortLabel3::new("6#W").unwrap(),
                name: "Drill".to_string(),
                description: None,
                container_id: Some(container_id.clone()),
                tag_ids: vec![],
                photo_rev: 2,
                created_at: 1_767_012_000_030,
                updated_at: 1_767_012_000_040,
                deleted_at: None,
            }],
            tags: vec![],
        }],
    };

    let media: Arc<dyn MediaStore> = store_with_override;
    let zip_bytes = build_account_export_zip(&export_data, &media).await.unwrap();
    let mut archive = ZipArchive::new(Cursor::new(zip_bytes)).unwrap();

    let mut got_container_photo = Vec::new();
    archive
        .by_name(&format!("{}/photos/{}.webp", ws_id, container_id))
        .unwrap()
        .read_to_end(&mut got_container_photo)
        .unwrap();
    assert_eq!(got_container_photo, container_webp);

    let mut got_object_photo = Vec::new();
    archive
        .by_name(&format!("{}/photos/{}.webp", ws_id, object_id))
        .unwrap()
        .read_to_end(&mut got_object_photo)
        .unwrap();
    assert_eq!(got_object_photo, object_webp);

    // Default get_webp_bytes returns Ok(None) when get_webp returns RedirectUrl and is not overridden
    let redirect_default: Arc<dyn MediaStore> = Arc::new(RedirectDefaultMediaStore);
    assert_eq!(
        redirect_default.get_webp_bytes(&ws_id, &object_id).await.unwrap(),
        None
    );
    let zip_without_photos = build_account_export_zip(&export_data, &redirect_default)
        .await
        .unwrap();
    let mut archive2 = ZipArchive::new(Cursor::new(zip_without_photos)).unwrap();
    assert!(archive2
        .by_name(&format!("{}/photos/{}.webp", ws_id, object_id))
        .is_err());
}

#[tokio::test]
async fn sync_mixed_entity_pagination_limit_2_returns_all_items_without_skips() {
    let CloudTestContext { services, auth, .. } = build_cloud_services();
    let app = build_router(services);

    let uid = UserId::new("sync_mixed_pag_user").unwrap();
    let token = "sync_mixed_pag_token";
    auth.seed_token(
        token,
        AuthIdentity {
            uid,
            email: Some("sync_pag@example.com".to_string()),
            display_name: Some("Sync User".to_string()),
        },
    )
    .await;

    let (st, me) = response_json(
        app.clone()
            .oneshot(
                Request::get("/v1/me")
                    .header(header::AUTHORIZATION, format!("Bearer {}", token))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let ws_id = me["user"]["defaultWorkspaceId"].as_str().unwrap().to_string();

    let create_container = |name: &str| {
        let app = app.clone();
        let ws_id = ws_id.clone();
        let name = name.to_string();
        async move {
            let (st, val) = response_json(
                app.oneshot(
                    Request::post(format!("/v1/workspaces/{}/containers", ws_id))
                        .header(header::AUTHORIZATION, format!("Bearer {}", token))
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(json!({ "name": name }).to_string()))
                        .unwrap(),
                )
                .await
                .unwrap(),
            )
            .await;
            assert_eq!(st, StatusCode::CREATED);
            val["id"].as_str().unwrap().to_string()
        }
    };

    let create_object = |name: &str, container_id: Option<String>| {
        let app = app.clone();
        let ws_id = ws_id.clone();
        let name = name.to_string();
        async move {
            let (st, val) = response_json(
                app.oneshot(
                    Request::post(format!("/v1/workspaces/{}/objects", ws_id))
                        .header(header::AUTHORIZATION, format!("Bearer {}", token))
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(
                            json!({ "name": name, "containerId": container_id }).to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap(),
            )
            .await;
            assert_eq!(st, StatusCode::CREATED);
            val["id"].as_str().unwrap().to_string()
        }
    };

    let create_tag = |name: &str| {
        let app = app.clone();
        let ws_id = ws_id.clone();
        let name = name.to_string();
        async move {
            let (st, val) = response_json(
                app.oneshot(
                    Request::post(format!("/v1/workspaces/{}/tags", ws_id))
                        .header(header::AUTHORIZATION, format!("Bearer {}", token))
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(json!({ "name": name }).to_string()))
                        .unwrap(),
                )
                .await
                .unwrap(),
            )
            .await;
            assert_eq!(st, StatusCode::CREATED);
            val["id"].as_str().unwrap().to_string()
        }
    };

    // Interleave containers, objects, and tags so their updatedAt windows overlap.
    // Previously, slicing containers first then objects then tags with limit=2
    // returned [c1, c2] on page 1, advanced nextSince to c2.updatedAt, and permanently
    // skipped o1 and t1.
    let c1 = create_container("C1").await;
    let o1 = create_object("O1", None).await;
    let t1 = create_tag("T1").await;
    let c2 = create_container("C2").await;
    let o2 = create_object("O2", Some(c2.clone())).await;
    let t2 = create_tag("T2").await;
    let c3 = create_container("C3").await;
    let o3 = create_object("O3", None).await;
    let t3 = create_tag("T3").await;

    let expected_ids: HashSet<String> = [
        c1.clone(),
        o1.clone(),
        t1.clone(),
        c2.clone(),
        o2.clone(),
        t2.clone(),
        c3.clone(),
        o3.clone(),
        t3.clone(),
    ]
    .into_iter()
    .collect();

    let mut seen_ids = Vec::new();
    let mut page_shapes = Vec::new();
    let mut since = 0u64;
    loop {
        let (st, page) = response_json(
            app.clone()
                .oneshot(
                    Request::get(format!(
                        "/v1/sync?workspaceId={}&since={}&limit=2",
                        ws_id, since
                    ))
                    .header(header::AUTHORIZATION, format!("Bearer {}", token))
                    .body(Body::empty())
                    .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::OK);

        let cs = page["containers"].as_array().unwrap();
        let os = page["objects"].as_array().unwrap();
        let ts = page["tags"].as_array().unwrap();
        let page_total = cs.len() + os.len() + ts.len();
        assert!(page_total <= 2, "page exceeded limit=2: {}", page_total);
        page_shapes.push((cs.len(), os.len(), ts.len()));

        for item in cs.iter().chain(os.iter()).chain(ts.iter()) {
            seen_ids.push(item["id"].as_str().unwrap().to_string());
        }

        since = page["nextSince"].as_u64().unwrap();
        if !page["hasMore"].as_bool().unwrap() {
            break;
        }
        assert_eq!(page_total, 2, "non-final page should be full");
    }

    assert_eq!(page_shapes, vec![(1, 1, 0), (1, 0, 1), (0, 1, 1), (1, 1, 0), (0, 0, 1)]);
    assert_eq!(seen_ids.len(), expected_ids.len(), "no duplicates or skips");
    let seen_set: HashSet<String> = seen_ids.into_iter().collect();
    assert_eq!(seen_set, expected_ids);

    // Also verify delta sync when two entities share the exact same updatedAt:
    // soft-deleting C2 updates C2 (tombstone) and reparents O2 at the same timestamp,
    // ordered by (updated_at, kind_rank, id) => C2 before O2, followed by T4 and C1 update.
    let (st, _) = response_json(
        app.clone()
            .oneshot(
                Request::post(format!("/v1/workspaces/{}/containers/{}/delete", ws_id, c2))
                    .header(header::AUTHORIZATION, format!("Bearer {}", token))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let t4 = create_tag("T4").await;
    let (st, _) = response_json(
        app.clone()
            .oneshot(
                Request::post(format!("/v1/workspaces/{}/containers/{}/update", ws_id, c1))
                    .header(header::AUTHORIZATION, format!("Bearer {}", token))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "name": "C1 Renamed",
                            "description": null,
                            "parentContainerId": null
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let mut delta_seen = Vec::new();
    let mut delta_pages = 0usize;
    let mut delta_since = since;
    loop {
        let (st, page) = response_json(
            app.clone()
                .oneshot(
                    Request::get(format!(
                        "/v1/sync?workspaceId={}&since={}&limit=2",
                        ws_id, delta_since
                    ))
                    .header(header::AUTHORIZATION, format!("Bearer {}", token))
                    .body(Body::empty())
                    .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        delta_pages += 1;

        let cs = page["containers"].as_array().unwrap();
        let os = page["objects"].as_array().unwrap();
        let ts = page["tags"].as_array().unwrap();
        assert!(cs.len() + os.len() + ts.len() <= 2);

        if delta_pages == 1 {
            assert_eq!(cs.len(), 1);
            assert_eq!(os.len(), 1);
            assert_eq!(ts.len(), 0);
            assert_eq!(cs[0]["id"], c2);
            assert!(cs[0]["deletedAt"].is_u64());
            assert_eq!(os[0]["id"], o2);
            assert!(os[0]["containerId"].is_null());
            assert_eq!(cs[0]["updatedAt"], os[0]["updatedAt"]);
            assert_eq!(page["hasMore"], true);
        }

        for item in cs.iter().chain(os.iter()).chain(ts.iter()) {
            delta_seen.push(item["id"].as_str().unwrap().to_string());
        }

        delta_since = page["nextSince"].as_u64().unwrap();
        if !page["hasMore"].as_bool().unwrap() {
            break;
        }
    }

    assert_eq!(delta_pages, 2);
    let expected_delta: HashSet<String> = [c2, o2, t4, c1].into_iter().collect();
    assert_eq!(delta_seen.len(), expected_delta.len());
    let delta_set: HashSet<String> = delta_seen.into_iter().collect();
    assert_eq!(delta_set, expected_delta);
}
