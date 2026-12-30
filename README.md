# qrstorage-core

Core Rust library crate for **QR Storage** (`qr-storage.net` / `q3.lu`), maintained by **Amporo Labs GmbH**.

Copyright (c) Amporo Labs GmbH. Licensed under the **GNU Affero General Public License v3.0 (`AGPL-3.0-only`)** (see [LICENSE](./LICENSE)).

## Modules

- `ids`: `EntityId16`, `QrToken6`, `ShortLabel3` (`HUMAN32` unambiguous 3-char uppercase shelf codes), `InviteToken`, `UserId`, and pure ID translators (`mint_entity_id`, `entity_id_timestamp_ms`, `mint_qr_token`, `qr_token_to_short_label`, `b64url_index`).
- `types`: Canonical `camelCase` DTOs, enums, `Capabilities`, `CoreConfig`, and print-bridge WebSocket frame types.
- `error`: `CoreError` with canonical `{ "error": { "code", "message", "retryable", "details" } }` JSON envelopes and HTTP status mapping (including `Retry-After` on `429`).
- `traits`: Deep-module Tier 1 (`AuthProvider`, `InventoryStore`, `MediaStore`, `EntitlementProvider`) and Tier 2 (`VisionAiProvider`, `CloudPrintBridge`, `WorkspaceInviteStore`) async traits plus `AppServices`.
- `media`: Magic-byte validation (`<= 10 MiB`), EXIF orientation normalization & 100% metadata stripping, 1:1 center-cropped `800x800` Lanczos3 WebP (`q=82`) storage encoding, and `<= 768x768` JPEG (`q=80`) AI preparation.
- `pdf`: Pure vector `printpdf` generator for all 5 label sheet templates (`a4_plain`, `a4_l7160`, `a4_l4736`, `letter_5160`, `letter_5163`) with QR V2-Q (`25x25`), bold `ShortLabel3`, `startCell` offset, and `X-QrStorage-Batch-Id` blank sheet minting.
- `export`: Streaming-friendly ZIP export archive (`manifest.json`, `{wsId}/inventory.json`, `containers.csv`, `objects.csv`, `tags.csv`, `photos/{itemId}.webp`).
- `router`: `GET`/`POST`-only Axum router (`build_router`) with CORS, rate limiting (`60 req/min` on `/v1/qr/{qrToken}`), RBAC, natural create idempotency (`200 OK` vs `201 Created`), and dynamic `Capabilities`.
- `test_doubles`: In-memory test doubles (`InMemoryAuthProvider`, `InMemoryInventoryStore`, `InMemoryMediaStore`, `InMemoryEntitlementProvider`, `MockVisionAiProvider`, `MockCloudPrintBridge`, `InMemoryWorkspaceInviteStore`) enabled under `cfg(test)` or `--features test-doubles`.

## Contributing & CLA

All contributions to this repository require accepting our [Contributor License Agreement](./CLA.md) (see [CONTRIBUTING.md](./CONTRIBUTING.md)). You keep copyright ownership of your contributions while granting Amporo Labs GmbH permission to distribute them under both AGPL-3.0 and commercial/proprietary licenses (such as QR Storage Cloud).

## Build & Test

Ensure Rust is on `PATH`:

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cargo build
cargo test
cargo clippy --all-targets
```
