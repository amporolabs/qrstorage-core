use std::io::BufWriter;

use bytes::Bytes;
use printpdf::path::{PaintMode, WindingOrder};
use printpdf::{
    BuiltinFont, Color, IndirectFontRef, Line, Mm, PdfDocument, PdfLayerReference, Point,
    Polygon, Rgb,
};
use qrcode::{Color as QrColor, EcLevel, QrCode, Version};

use crate::error::CoreError;
use crate::ids::ShortLabel3;
use crate::types::{PdfMode, PdfTemplate};

pub const DEFAULT_FOOTER_TEXT: &str = "qr-storage.net";

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PdfSheetGeometry {
    pub page_width_mm: f32,
    pub page_height_mm: f32,
    pub cols: usize,
    pub rows: usize,
    pub cell_width_mm: f32,
    pub cell_height_mm: f32,
    pub top_margin_mm: f32,
    pub left_margin_mm: f32,
    pub pitch_x_mm: f32,
    pub pitch_y_mm: f32,
    pub qr_size_mm: f32,
    pub crop_marks: bool,
}

impl PdfSheetGeometry {
    pub const fn cells_per_page(&self) -> usize {
        self.cols * self.rows
    }
}

pub const fn template_geometry(template: PdfTemplate) -> PdfSheetGeometry {
    match template {
        PdfTemplate::A4Plain => PdfSheetGeometry {
            page_width_mm: 210.0,
            page_height_mm: 297.0,
            cols: 3,
            rows: 7,
            cell_width_mm: 62.0,
            cell_height_mm: 38.0,
            top_margin_mm: 15.5,
            left_margin_mm: 12.0,
            pitch_x_mm: 62.0,
            pitch_y_mm: 38.0,
            qr_size_mm: 26.0,
            crop_marks: true,
        },
        PdfTemplate::A4L7160 => PdfSheetGeometry {
            page_width_mm: 210.0,
            page_height_mm: 297.0,
            cols: 3,
            rows: 7,
            cell_width_mm: 63.5,
            cell_height_mm: 38.1,
            top_margin_mm: 15.15,
            left_margin_mm: 7.25,
            pitch_x_mm: 66.0,
            pitch_y_mm: 38.1,
            qr_size_mm: 26.0,
            crop_marks: false,
        },
        PdfTemplate::A4L4736 => PdfSheetGeometry {
            page_width_mm: 210.0,
            page_height_mm: 297.0,
            cols: 4,
            rows: 12,
            cell_width_mm: 45.7,
            cell_height_mm: 21.2,
            top_margin_mm: 21.5,
            left_margin_mm: 9.75,
            pitch_x_mm: 48.25,
            pitch_y_mm: 21.2,
            qr_size_mm: 16.0,
            crop_marks: false,
        },
        PdfTemplate::Letter5160 => PdfSheetGeometry {
            page_width_mm: 215.9,
            page_height_mm: 279.4,
            cols: 3,
            rows: 10,
            cell_width_mm: 66.675,
            cell_height_mm: 25.4,
            top_margin_mm: 12.7,
            left_margin_mm: 4.76,
            pitch_x_mm: 69.85,
            pitch_y_mm: 25.4,
            qr_size_mm: 19.5,
            crop_marks: false,
        },
        PdfTemplate::Letter5163 => PdfSheetGeometry {
            page_width_mm: 215.9,
            page_height_mm: 279.4,
            cols: 2,
            rows: 5,
            cell_width_mm: 101.6,
            cell_height_mm: 50.8,
            top_margin_mm: 12.7,
            left_margin_mm: 3.97,
            pitch_x_mm: 106.36,
            pitch_y_mm: 50.8,
            qr_size_mm: 38.0,
            crop_marks: false,
        },
    }
}

#[derive(Debug, Clone)]
pub struct PdfLabelItem {
    pub qr_url: String,
    pub short_code: ShortLabel3,
    pub name: Option<String>,
}

/// Generates a pure vector PDF label sheet for the requested template, mode, labels, and `start_cell`.
pub fn generate_labels_pdf(
    template: PdfTemplate,
    mode: PdfMode,
    items: &[PdfLabelItem],
    start_cell: u16,
) -> Result<Bytes, CoreError> {
    if items.is_empty() {
        return Err(CoreError::validation("At least 1 label is required"));
    }
    let geom = template_geometry(template);
    let cells_per_page = geom.cells_per_page();
    let start = start_cell as usize;
    if start >= cells_per_page {
        return Err(CoreError::validation(format!(
            "startCell ({}) must be less than cells per page ({}) for template '{}'",
            start,
            cells_per_page,
            template.as_slug()
        )));
    }

    let (doc, first_page, first_layer) = PdfDocument::new(
        format!("QR Storage Labels ({})", template.as_slug()),
        Mm(geom.page_width_mm),
        Mm(geom.page_height_mm),
        "Labels",
    );

    let font_bold = doc
        .add_builtin_font(BuiltinFont::HelveticaBold)
        .map_err(|e| CoreError::internal(format!("PDF font error: {}", e)))?;
    let font_regular = doc
        .add_builtin_font(BuiltinFont::Helvetica)
        .map_err(|e| CoreError::internal(format!("PDF font error: {}", e)))?;

    let mut current_page_idx = 0usize;
    let mut layer = doc.get_page(first_page).get_layer(first_layer);
    if geom.crop_marks {
        draw_crop_marks(&layer, &geom);
    }

    for (idx, item) in items.iter().enumerate() {
        let abs_slot = start + idx;
        let page_idx = abs_slot / cells_per_page;
        let slot_in_page = abs_slot % cells_per_page;

        if page_idx > current_page_idx {
            let (p, l) = doc.add_page(
                Mm(geom.page_width_mm),
                Mm(geom.page_height_mm),
                format!("Labels {}", page_idx + 1),
            );
            layer = doc.get_page(p).get_layer(l);
            if geom.crop_marks {
                draw_crop_marks(&layer, &geom);
            }
            current_page_idx = page_idx;
        }

        let row = slot_in_page / geom.cols;
        let col = slot_in_page % geom.cols;

        let cell_left = geom.left_margin_mm + (col as f32) * geom.pitch_x_mm;
        let cell_top = geom.page_height_mm - geom.top_margin_mm - (row as f32) * geom.pitch_y_mm;
        let cell_bottom = cell_top - geom.cell_height_mm;

        draw_label_cell(
            &layer,
            &geom,
            mode,
            item,
            cell_left,
            cell_bottom,
            &font_bold,
            &font_regular,
        )?;
    }

    let mut buf = Vec::new();
    doc.save(&mut BufWriter::new(&mut buf))
        .map_err(|e| CoreError::internal(format!("Failed to write PDF: {}", e)))?;
    Ok(Bytes::from(buf))
}

/// Encodes `qr_url` as QR V2-Q (`25x25`, ECC-Q) when `<= 20` bytes, or minimum version ECC-M
/// when longer (self-hosted custom base URLs).
pub fn encode_qr_matrix(qr_url: &str) -> Result<QrCode, CoreError> {
    if qr_url.len() <= 20 {
        QrCode::with_version(qr_url.as_bytes(), Version::Normal(2), EcLevel::Q)
            .map_err(|e| CoreError::internal(format!("QR V2-Q encode failed: {}", e)))
    } else {
        QrCode::with_error_correction_level(qr_url.as_bytes(), EcLevel::M)
            .map_err(|e| CoreError::internal(format!("QR ECC-M encode failed: {}", e)))
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_label_cell(
    layer: &PdfLayerReference,
    geom: &PdfSheetGeometry,
    mode: PdfMode,
    item: &PdfLabelItem,
    cell_left: f32,
    cell_bottom: f32,
    font_bold: &IndirectFontRef,
    font_regular: &IndirectFontRef,
) -> Result<(), CoreError> {
    let qr = encode_qr_matrix(&item.qr_url)?;
    let modules = qr.width();
    let qr_pad_y = ((geom.cell_height_mm - geom.qr_size_mm) / 2.0).max(1.5);
    let qr_pad_x = qr_pad_y.clamp(1.8, 4.0);
    let qr_x = cell_left + qr_pad_x;
    let qr_y = cell_bottom + qr_pad_y;

    let mod_mm = geom.qr_size_mm / (modules as f32);

    // Pure-white quiet zone background behind QR modules isn't strictly required on white paper,
    // draw dark module runs as filled black vector polygons.
    layer.set_fill_color(Color::Rgb(Rgb::new(0.0, 0.0, 0.0, None)));
    for r in 0..modules {
        let mut c = 0;
        while c < modules {
            if qr[(c, r)] == QrColor::Dark {
                let start_c = c;
                while c < modules && qr[(c, r)] == QrColor::Dark {
                    c += 1;
                }
                let x0 = qr_x + (start_c as f32) * mod_mm;
                let x1 = qr_x + (c as f32) * mod_mm;
                let y1 = qr_y + geom.qr_size_mm - (r as f32) * mod_mm;
                let y0 = y1 - mod_mm;
                draw_filled_rect(layer, x0, y0, x1, y1);
            } else {
                c += 1;
            }
        }
    }

    let text_x = qr_x + geom.qr_size_mm + (geom.cell_height_mm * 0.08).clamp(2.0, 4.5);
    let text_avail_w = (cell_left + geom.cell_width_mm - text_x - 1.5).max(8.0);

    // Font sizing proportional to cell height
    let (code_pt, name_pt, footer_pt) = if geom.cell_height_mm <= 22.0 {
        (13.0, 7.0, 5.5)
    } else if geom.cell_height_mm <= 26.5 {
        (16.0, 8.0, 6.0)
    } else if geom.cell_height_mm <= 40.0 {
        (21.0, 9.5, 6.5)
    } else {
        (28.0, 12.0, 8.0)
    };

    let spaced_code = item.short_code.spaced();
    let code_y = if mode == PdfMode::Items && item.name.is_some() {
        cell_bottom + geom.cell_height_mm * 0.56
    } else {
        cell_bottom + geom.cell_height_mm * 0.48
    };

    layer.set_fill_color(Color::Rgb(Rgb::new(0.05, 0.07, 0.11, None)));
    layer.use_text(spaced_code, code_pt, Mm(text_x), Mm(code_y), font_bold);

    if mode == PdfMode::Items {
        if let Some(raw_name) = &item.name {
            let safe_name = sanitize_pdf_text(raw_name);
            let max_chars = ((text_avail_w / (name_pt * 0.20)).floor() as usize).max(6);
            let truncated = truncate_chars(&safe_name, max_chars);
            let name_y = code_y - (name_pt * 0.46) - 1.2;
            layer.set_fill_color(Color::Rgb(Rgb::new(0.22, 0.27, 0.35, None)));
            layer.use_text(truncated, name_pt, Mm(text_x), Mm(name_y), font_regular);
        }
    }

    let footer_y = cell_bottom + (geom.cell_height_mm * 0.12).clamp(2.0, 4.5);
    layer.set_fill_color(Color::Rgb(Rgb::new(0.45, 0.51, 0.60, None)));
    layer.use_text(
        DEFAULT_FOOTER_TEXT,
        footer_pt,
        Mm(text_x),
        Mm(footer_y),
        font_regular,
    );

    Ok(())
}

fn draw_filled_rect(layer: &PdfLayerReference, x0: f32, y0: f32, x1: f32, y1: f32) {
    let poly = Polygon {
        rings: vec![vec![
            (Point::new(Mm(x0), Mm(y0)), false),
            (Point::new(Mm(x1), Mm(y0)), false),
            (Point::new(Mm(x1), Mm(y1)), false),
            (Point::new(Mm(x0), Mm(y1)), false),
        ]],
        mode: PaintMode::Fill,
        winding_order: WindingOrder::NonZero,
    };
    layer.add_polygon(poly);
}

fn draw_crop_marks(layer: &PdfLayerReference, geom: &PdfSheetGeometry) {
    layer.set_outline_color(Color::Rgb(Rgb::new(0.75, 0.78, 0.82, None)));
    layer.set_outline_thickness(0.15);

    let grid_left = geom.left_margin_mm;
    let grid_right = geom.left_margin_mm + (geom.cols as f32) * geom.pitch_x_mm;
    let grid_top = geom.page_height_mm - geom.top_margin_mm;
    let grid_bottom = grid_top - (geom.rows as f32) * geom.pitch_y_mm;

    for col in 0..=geom.cols {
        let x = grid_left + (col as f32) * geom.pitch_x_mm;
        let line = Line {
            points: vec![
                (Point::new(Mm(x), Mm(grid_bottom)), false),
                (Point::new(Mm(x), Mm(grid_top)), false),
            ],
            is_closed: false,
        };
        layer.add_line(line);
    }

    for row in 0..=geom.rows {
        let y = grid_top - (row as f32) * geom.pitch_y_mm;
        let line = Line {
            points: vec![
                (Point::new(Mm(grid_left), Mm(y)), false),
                (Point::new(Mm(grid_right), Mm(y)), false),
            ],
            is_closed: false,
        };
        layer.add_line(line);
    }
}

fn sanitize_pdf_text(s: &str) -> String {
    s.chars()
        .map(|c| {
            if (c.is_ascii() && !c.is_ascii_control()) || ('\u{00A0}'..='\u{00FF}').contains(&c) {
                c
            } else {
                '?'
            }
        })
        .collect()
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        s.to_string()
    } else if max_chars <= 3 {
        s.chars().take(max_chars).collect()
    } else {
        let mut out: String = s.chars().take(max_chars - 3).collect();
        out.push_str("...");
        out
    }
}
