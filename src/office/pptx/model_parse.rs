//! OOXML PresentationML (`.pptx`) parser: OPC relationships, slide ordering,
//! titles/text shapes, tables, speaker notes, metadata, and limitation diagnostics.

use crate::hash_bytes;
use crate::office::capability::{Diagnostic, FormatCapabilities, FormatKind, PackageLimits};
use crate::office::error::{OfficeError, OfficeResult};
use crate::office::model::{
    Anchor, Document, DocumentContent, DocumentMetadata, ReadOptions, Slide, SlideShape,
    SlideShapeKind, Table, TableCell, TableRow, clip_preview,
};
use crate::office::pptx::xml::{XmlElement, parse_xml};
use crate::office::pptx::zip::ZipPackage;
use std::collections::{BTreeMap, HashSet};
use std::path::Path;

const REL_OFFICE_DOC_SUFFIX: &str = "/officeDocument";
const REL_CORE_PROPS_SUFFIX: &str = "/core-properties";
const REL_SLIDE_LAYOUT_SUFFIX: &str = "/slideLayout";
const REL_NOTES_SLIDE_SUFFIX: &str = "/notesSlide";

/// Parsed relationship entry from an OPC `.rels` part.
#[derive(Clone, Debug)]
pub(crate) struct Relationship {
    pub id: String,
    pub rel_type: String,
    pub target: String,
    pub external: bool,
}

/// Internal slide index record tying a 0-based slide index to its OOXML parts.
#[derive(Clone, Debug)]
pub(crate) struct SlideRef {
    pub slide_index: usize,
    pub slide_part: String,
    pub layout_part: Option<String>,
    pub notes_part: Option<String>,
}

/// Resolved package index for a parsed PPTX archive.
#[derive(Clone, Debug)]
pub(crate) struct PptxPackageIndex {
    pub core_props_part: Option<String>,
    pub slides: Vec<SlideRef>,
}

/// Resolved editable or read-only shape entry inside a slide XML document.
#[derive(Clone, Debug)]
pub(crate) struct ParsedShape {
    pub shape: SlideShape,
    /// Exact `(start, end)` byte span of the `<p:txBody>` for text shapes.
    pub tx_body_span: Option<(usize, usize)>,
    /// Exact `(start, end)` byte span of `<a:txBody>` for each `(row, col)` table cell.
    pub cell_tx_body_spans: BTreeMap<(usize, usize), (usize, usize)>,
    /// Exact `(start, end)` byte spans of `<a:p>` paragraphs inside `<p:txBody>`.
    pub paragraph_spans: Vec<(usize, usize)>,
}

/// Parse OPC relationships for `source_part` (pass `""` for root `_rels/.rels`).
pub(crate) fn parse_relationships(
    pkg: &ZipPackage,
    source_part: &str,
) -> OfficeResult<Vec<Relationship>> {
    let rels_path = rels_path_for(source_part);
    let Some(xml) = pkg.part_utf8(&rels_path)? else {
        return Ok(Vec::new());
    };
    let root = parse_xml(xml, &rels_path)?;
    if root.local_name != "Relationships" {
        return Err(OfficeError::malformed(
            FormatKind::Pptx,
            format!("Expected <Relationships> root in '{rels_path}'"),
        ));
    }
    let mut rels = Vec::new();
    for el in root.children_named("Relationship") {
        let Some(id) = el.attr("Id") else {
            continue;
        };
        let Some(rel_type) = el.attr("Type") else {
            continue;
        };
        let Some(raw_target) = el.attr("Target") else {
            continue;
        };
        let external = el
            .attr("TargetMode")
            .is_some_and(|m| m.eq_ignore_ascii_case("External"));
        let target = if external {
            raw_target.to_owned()
        } else {
            resolve_opc_target(source_part, raw_target)?
        };
        rels.push(Relationship {
            id: id.to_owned(),
            rel_type: rel_type.to_owned(),
            target,
            external,
        });
    }
    Ok(rels)
}

/// Compute the OPC `.rels` archive path for a source part.
pub(crate) fn rels_path_for(source_part: &str) -> String {
    if source_part.is_empty() {
        return "_rels/.rels".to_owned();
    }
    match source_part.rsplit_once('/') {
        Some((dir, file)) => format!("{dir}/_rels/{file}.rels"),
        None => format!("_rels/{source_part}.rels"),
    }
}

/// Resolve an internal OPC relationship target relative to `source_part`,
/// rejecting path traversal outside the archive root.
pub(crate) fn resolve_opc_target(source_part: &str, target: &str) -> OfficeResult<String> {
    if target.contains(['\\', ':']) || target.chars().any(char::is_control) {
        return Err(OfficeError::resource_limit(
            Some(FormatKind::Pptx),
            format!("Unsafe OPC relationship target '{target}'"),
        ));
    }
    let mut stack: Vec<&str> = Vec::new();
    let rel = if let Some(stripped) = target.strip_prefix('/') {
        stripped
    } else {
        if let Some((dir, _)) = source_part.rsplit_once('/') {
            for seg in dir.split('/') {
                if !seg.is_empty() {
                    stack.push(seg);
                }
            }
        }
        target
    };
    for seg in rel.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if stack.pop().is_none() {
                    return Err(OfficeError::resource_limit(
                        Some(FormatKind::Pptx),
                        format!("OPC relationship target '{target}' escapes package root"),
                    ));
                }
            }
            part => stack.push(part),
        }
    }
    let resolved = stack.join("/");
    PackageLimits::validate_archive_entry_name(&resolved)
        .map_err(|e| e.with_format(FormatKind::Pptx))?;
    Ok(resolved)
}

/// Index a parsed PPTX ZIP package: find presentation part, core properties,
/// and ordered slide references.
pub(crate) fn index_package(pkg: &ZipPackage) -> OfficeResult<PptxPackageIndex> {
    let root_rels = parse_relationships(pkg, "")?;
    let presentation_part = root_rels
        .iter()
        .find(|r| !r.external && r.rel_type.ends_with(REL_OFFICE_DOC_SUFFIX))
        .map(|r| r.target.clone())
        .unwrap_or_else(|| "ppt/presentation.xml".to_owned());

    let core_props_part = root_rels
        .iter()
        .find(|r| !r.external && r.rel_type.ends_with(REL_CORE_PROPS_SUFFIX))
        .map(|r| r.target.clone())
        .or_else(|| {
            pkg.part("docProps/core.xml")
                .map(|_| "docProps/core.xml".to_owned())
        });

    let pres_xml = pkg.part_utf8(&presentation_part)?.ok_or_else(|| {
        OfficeError::malformed(
            FormatKind::Pptx,
            format!("Missing presentation root part '{presentation_part}'"),
        )
    })?;
    let pres_root = parse_xml(pres_xml, &presentation_part)?;
    if pres_root.local_name != "presentation" {
        return Err(OfficeError::malformed(
            FormatKind::Pptx,
            format!(
                "Expected <presentation> root in '{presentation_part}', found <{}>",
                pres_root.raw_name
            ),
        ));
    }

    let pres_rels = parse_relationships(pkg, &presentation_part)?;
    let pres_rel_map: BTreeMap<&str, &Relationship> =
        pres_rels.iter().map(|r| (r.id.as_str(), r)).collect();

    let mut slides = Vec::new();
    if let Some(sld_id_lst) = pres_root.find_child("sldIdLst") {
        for sld_id in sld_id_lst.children_named("sldId") {
            let rid = sld_id
                .attr_raw("r:id")
                .or_else(|| {
                    sld_id
                        .attrs
                        .iter()
                        .find(|a| a.local_name == "id" && a.raw_name.contains(':'))
                        .map(|a| a.value.as_str())
                })
                .ok_or_else(|| {
                    OfficeError::malformed(
                        FormatKind::Pptx,
                        format!("Slide entry in '{presentation_part}' is missing r:id"),
                    )
                })?;
            let rel = pres_rel_map.get(rid).ok_or_else(|| {
                OfficeError::malformed(
                    FormatKind::Pptx,
                    format!("Unresolved slide relationship '{rid}' in '{presentation_part}'"),
                )
            })?;
            if rel.external {
                return Err(OfficeError::malformed(
                    FormatKind::Pptx,
                    format!("Slide relationship '{rid}' cannot be external"),
                ));
            }
            if pkg.part(&rel.target).is_none() {
                return Err(OfficeError::malformed(
                    FormatKind::Pptx,
                    format!(
                        "Referenced slide part '{}' is missing from archive",
                        rel.target
                    ),
                ));
            }
            let slide_rels = parse_relationships(pkg, &rel.target)?;
            let layout_part = slide_rels
                .iter()
                .find(|r| !r.external && r.rel_type.ends_with(REL_SLIDE_LAYOUT_SUFFIX))
                .map(|r| r.target.clone());
            let notes_part = slide_rels
                .iter()
                .find(|r| !r.external && r.rel_type.ends_with(REL_NOTES_SLIDE_SUFFIX))
                .map(|r| r.target.clone());

            slides.push(SlideRef {
                slide_index: slides.len(),
                slide_part: rel.target.clone(),
                layout_part,
                notes_part,
            });
        }
    }

    Ok(PptxPackageIndex {
        core_props_part,
        slides,
    })
}

/// Parse `docProps/core.xml` metadata into [`DocumentMetadata`].
pub(crate) fn parse_core_metadata(
    pkg: &ZipPackage,
    core_props_part: Option<&str>,
    raw_bytes: &[u8],
    slide_count: usize,
) -> OfficeResult<DocumentMetadata> {
    let mut meta = DocumentMetadata {
        file_size_bytes: raw_bytes.len() as u64,
        sha256: hash_bytes(raw_bytes),
        slide_count: Some(slide_count),
        ..DocumentMetadata::default()
    };
    let Some(part_path) = core_props_part else {
        return Ok(meta);
    };
    let Some(xml) = pkg.part_utf8(part_path)? else {
        return Ok(meta);
    };
    let root = parse_xml(xml, part_path)?;
    for child in root.child_elements() {
        let text = child.direct_text();
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        match child.local_name.as_str() {
            "title" => meta.title = Some(trimmed.to_owned()),
            "creator" => meta.author = Some(trimmed.to_owned()),
            "subject" => meta.subject = Some(trimmed.to_owned()),
            "description" => meta.description = Some(trimmed.to_owned()),
            "created" => meta.created = Some(trimmed.to_owned()),
            "modified" => meta.modified = Some(trimmed.to_owned()),
            "language" => meta.language = Some(trimmed.to_owned()),
            _ => {}
        }
    }
    Ok(meta)
}

/// Extract text from a DrawingML `<a:p>` paragraph element.
pub(crate) fn extract_paragraph_text(p_el: &XmlElement) -> String {
    let mut out = String::new();
    for child in p_el.child_elements() {
        match child.local_name.as_str() {
            "r" | "fld" => {
                for t in child.children_named("t") {
                    out.push_str(&t.direct_text());
                }
            }
            "br" => out.push('\n'),
            "tab" => out.push('\t'),
            _ => {}
        }
    }
    out
}

/// Extract all `<a:p>` paragraphs and their spans from a `<txBody>` element.
pub(crate) fn extract_tx_body_paragraphs(
    tx_body: &XmlElement,
) -> (Vec<String>, Vec<(usize, usize)>) {
    let mut texts = Vec::new();
    let mut spans = Vec::new();
    for p_el in tx_body.children_named("p") {
        texts.push(extract_paragraph_text(p_el));
        spans.push(p_el.span);
    }
    (texts, spans)
}

/// Parse all shapes on a single slide XML root, returning parsed shapes plus any
/// non-blocking limitation diagnostics for SmartArt, charts, animations, or transitions.
pub(crate) fn parse_slide_shapes(
    slide_root: &XmlElement,
    slide_index: usize,
) -> (Vec<ParsedShape>, Vec<Diagnostic>) {
    let mut parsed = Vec::new();
    let mut diagnostics = Vec::new();
    let mut used_ids = HashSet::new();
    let mut next_table_index = 0usize;
    let mut fallback_seq = 1usize;

    if let Some(c_sld) = slide_root.find_child("cSld")
        && let Some(sp_tree) = c_sld.find_child("spTree")
    {
        walk_shape_container(
            sp_tree,
            slide_index,
            &mut used_ids,
            &mut next_table_index,
            &mut fallback_seq,
            &mut parsed,
            &mut diagnostics,
        );
    }

    if slide_root.find_child("timing").is_some() {
        diagnostics.push(
            Diagnostic::info(
                "pptx_smartart_charts_animations_unsupported",
                "Slide contains animation timelines (<p:timing>); preserved untouched during edits.",
            )
            .with_anchor(Anchor::Slide { slide_index }),
        );
    }
    if slide_root.find_child("transition").is_some() {
        diagnostics.push(
            Diagnostic::info(
                "pptx_smartart_charts_animations_unsupported",
                "Slide contains transition metadata (<p:transition>); preserved untouched during edits.",
            )
            .with_anchor(Anchor::Slide { slide_index }),
        );
    }

    (parsed, diagnostics)
}

fn walk_shape_container(
    container: &XmlElement,
    slide_index: usize,
    used_ids: &mut HashSet<String>,
    next_table_index: &mut usize,
    fallback_seq: &mut usize,
    out: &mut Vec<ParsedShape>,
    diagnostics: &mut Vec<Diagnostic>,
) {
    for child in container.child_elements() {
        match child.local_name.as_str() {
            "sp" => {
                if let Some(shape) = parse_sp_element(child, slide_index, used_ids, fallback_seq) {
                    out.push(shape);
                }
            }
            "graphicFrame" => {
                if let Some(shape) = parse_graphic_frame(
                    child,
                    slide_index,
                    used_ids,
                    next_table_index,
                    fallback_seq,
                    diagnostics,
                ) {
                    out.push(shape);
                }
            }
            "pic" => {
                let (raw_id, name) = extract_cnvpr(child, "nvPicPr", fallback_seq);
                let id = alloc_unique_id("pic", &raw_id, used_ids);
                let anchor = Anchor::SlideShape {
                    slide_index,
                    shape_id: id.clone(),
                    paragraph_index: None,
                };
                out.push(ParsedShape {
                    shape: SlideShape {
                        id,
                        name,
                        kind: SlideShapeKind::ImagePlaceholder,
                        anchor,
                        paragraphs: Vec::new(),
                        table: None,
                    },
                    tx_body_span: None,
                    cell_tx_body_spans: BTreeMap::new(),
                    paragraph_spans: Vec::new(),
                });
            }
            "grpSp" => {
                walk_shape_container(
                    child,
                    slide_index,
                    used_ids,
                    next_table_index,
                    fallback_seq,
                    out,
                    diagnostics,
                );
            }
            _ => {}
        }
    }
}

fn parse_sp_element(
    sp_el: &XmlElement,
    slide_index: usize,
    used_ids: &mut HashSet<String>,
    fallback_seq: &mut usize,
) -> Option<ParsedShape> {
    let (raw_id, name) = extract_cnvpr(sp_el, "nvSpPr", fallback_seq);
    let ph_type = sp_el
        .find_child("nvSpPr")
        .and_then(|nv| nv.find_child("nvPr"))
        .and_then(|nvpr| nvpr.find_child("ph"))
        .and_then(|ph| ph.attr("type"));

    let tx_body = sp_el.find_child("txBody");
    let kind = match ph_type {
        Some("title" | "ctrTitle") => SlideShapeKind::Title,
        Some("subTitle") => SlideShapeKind::Subtitle,
        Some("body") => SlideShapeKind::Body,
        _ => {
            if tx_body.is_some() {
                SlideShapeKind::TextBox
            } else {
                SlideShapeKind::Other {
                    name: name.clone().unwrap_or_else(|| "shape".to_owned()),
                }
            }
        }
    };

    let id = alloc_unique_id("sp", &raw_id, used_ids);
    let (paragraphs, paragraph_spans, tx_body_span) = match tx_body {
        Some(tb) => {
            let (paras, spans) = extract_tx_body_paragraphs(tb);
            (paras, spans, Some(tb.span))
        }
        None => (Vec::new(), Vec::new(), None),
    };

    Some(ParsedShape {
        shape: SlideShape {
            id: id.clone(),
            name,
            kind,
            anchor: Anchor::SlideShape {
                slide_index,
                shape_id: id,
                paragraph_index: None,
            },
            paragraphs,
            table: None,
        },
        tx_body_span,
        cell_tx_body_spans: BTreeMap::new(),
        paragraph_spans,
    })
}

fn parse_graphic_frame(
    gf_el: &XmlElement,
    slide_index: usize,
    used_ids: &mut HashSet<String>,
    next_table_index: &mut usize,
    fallback_seq: &mut usize,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<ParsedShape> {
    let (raw_id, name) = extract_cnvpr(gf_el, "nvGraphicFramePr", fallback_seq);
    let graphic_data = gf_el
        .find_child("graphic")
        .and_then(|g| g.find_child("graphicData"));
    let uri = graphic_data.and_then(|gd| gd.attr("uri")).unwrap_or("");

    if let Some(tbl_el) = graphic_data.and_then(|gd| gd.find_child("tbl")) {
        let id = alloc_unique_id("tbl", &raw_id, used_ids);
        let table_index = *next_table_index;
        *next_table_index += 1;
        let first_row_header = tbl_el
            .find_child("tblPr")
            .and_then(|pr| pr.attr("firstRow"))
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));

        let mut rows = Vec::new();
        let mut cell_tx_body_spans = BTreeMap::new();
        for (r_idx, tr_el) in tbl_el.children_named("tr").enumerate() {
            let mut cells = Vec::new();
            for (c_idx, tc_el) in tr_el.children_named("tc").enumerate() {
                let col_span = tc_el
                    .attr("gridSpan")
                    .and_then(|v| v.parse::<usize>().ok())
                    .filter(|&n| n >= 1)
                    .unwrap_or(1);
                let row_span = tc_el
                    .attr("rowSpan")
                    .and_then(|v| v.parse::<usize>().ok())
                    .filter(|&n| n >= 1)
                    .unwrap_or(1);
                let text = if let Some(tb) = tc_el.find_child("txBody") {
                    cell_tx_body_spans.insert((r_idx, c_idx), tb.span);
                    let (paras, _) = extract_tx_body_paragraphs(tb);
                    paras.join("\n")
                } else {
                    String::new()
                };
                cells.push(TableCell {
                    anchor: Anchor::SlideTableCell {
                        slide_index,
                        shape_id: id.clone(),
                        row: r_idx,
                        col: c_idx,
                    },
                    text,
                    col_span,
                    row_span,
                });
            }
            rows.push(TableRow { cells });
        }

        let headers = if first_row_header {
            rows.first()
                .map(|r| r.cells.iter().map(|c| c.text.clone()).collect())
                .unwrap_or_default()
        } else {
            Vec::new()
        };

        return Some(ParsedShape {
            shape: SlideShape {
                id: id.clone(),
                name,
                kind: SlideShapeKind::Table,
                anchor: Anchor::SlideShape {
                    slide_index,
                    shape_id: id,
                    paragraph_index: None,
                },
                paragraphs: Vec::new(),
                table: Some(Table {
                    index: table_index,
                    headers,
                    rows,
                }),
            },
            tx_body_span: None,
            cell_tx_body_spans,
            paragraph_spans: Vec::new(),
        });
    }

    if uri.contains("chart") || graphic_data.is_some_and(|gd| gd.has_descendant("chart")) {
        let id = alloc_unique_id("chart", &raw_id, used_ids);
        let anchor = Anchor::SlideShape {
            slide_index,
            shape_id: id.clone(),
            paragraph_index: None,
        };
        diagnostics.push(
            Diagnostic::info(
                "pptx_smartart_charts_animations_unsupported",
                format!("Embedded chart shape '{id}' is preserved untouched and cannot be edited."),
            )
            .with_anchor(anchor.clone()),
        );
        return Some(ParsedShape {
            shape: SlideShape {
                id,
                name,
                kind: SlideShapeKind::ChartPlaceholder,
                anchor,
                paragraphs: Vec::new(),
                table: None,
            },
            tx_body_span: None,
            cell_tx_body_spans: BTreeMap::new(),
            paragraph_spans: Vec::new(),
        });
    }

    if uri.contains("diagram") || graphic_data.is_some_and(|gd| gd.has_descendant("relIds")) {
        let id = alloc_unique_id("smartart", &raw_id, used_ids);
        let anchor = Anchor::SlideShape {
            slide_index,
            shape_id: id.clone(),
            paragraph_index: None,
        };
        diagnostics.push(
            Diagnostic::info(
                "pptx_smartart_charts_animations_unsupported",
                format!(
                    "SmartArt diagram shape '{id}' is preserved untouched and cannot be edited."
                ),
            )
            .with_anchor(anchor.clone()),
        );
        return Some(ParsedShape {
            shape: SlideShape {
                id,
                name,
                kind: SlideShapeKind::SmartArtPlaceholder,
                anchor,
                paragraphs: Vec::new(),
                table: None,
            },
            tx_body_span: None,
            cell_tx_body_spans: BTreeMap::new(),
            paragraph_spans: Vec::new(),
        });
    }

    let id = alloc_unique_id("obj", &raw_id, used_ids);
    let anchor = Anchor::SlideShape {
        slide_index,
        shape_id: id.clone(),
        paragraph_index: None,
    };
    diagnostics.push(
        Diagnostic::info(
            "pptx_smartart_charts_animations_unsupported",
            format!("Unsupported graphicFrame '{id}' is preserved untouched."),
        )
        .with_anchor(anchor.clone()),
    );
    Some(ParsedShape {
        shape: SlideShape {
            id,
            name,
            kind: SlideShapeKind::Other {
                name: "graphic_frame".to_owned(),
            },
            anchor,
            paragraphs: Vec::new(),
            table: None,
        },
        tx_body_span: None,
        cell_tx_body_spans: BTreeMap::new(),
        paragraph_spans: Vec::new(),
    })
}

/// Find the editable notes body `<p:sp>` inside a notesSlide XML root and return
/// its `<p:txBody>` element.
pub(crate) fn find_notes_body_tx_body(notes_root: &XmlElement) -> Option<&XmlElement> {
    let sp_tree = notes_root.find_child("cSld")?.find_child("spTree")?;
    // First pass: explicit <p:ph type="body"/> placeholder.
    for sp in sp_tree.children_named("sp") {
        let ph_type = sp
            .find_child("nvSpPr")
            .and_then(|nv| nv.find_child("nvPr"))
            .and_then(|nvpr| nvpr.find_child("ph"))
            .and_then(|ph| ph.attr("type"));
        if ph_type == Some("body")
            && let Some(tb) = sp.find_child("txBody")
        {
            return Some(tb);
        }
    }
    // Second pass: first text shape that is not slide image/number/header/footer/date.
    for sp in sp_tree.children_named("sp") {
        let ph_type = sp
            .find_child("nvSpPr")
            .and_then(|nv| nv.find_child("nvPr"))
            .and_then(|nvpr| nvpr.find_child("ph"))
            .and_then(|ph| ph.attr("type"));
        if !matches!(ph_type, Some("sldImg" | "sldNum" | "hdr" | "ftr" | "dt"))
            && let Some(tb) = sp.find_child("txBody")
        {
            return Some(tb);
        }
    }
    None
}

/// Parse a slide layout XML part's human-readable name (`<p:cSld name="...">`).
fn read_layout_name(pkg: &ZipPackage, layout_part: Option<&str>) -> OfficeResult<Option<String>> {
    let Some(part) = layout_part else {
        return Ok(None);
    };
    let Some(xml) = pkg.part_utf8(part)? else {
        return Ok(None);
    };
    let root = parse_xml(xml, part)?;
    Ok(root
        .find_child("cSld")
        .and_then(|c| c.attr("name"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned))
}

/// Parse a complete PPTX byte slice into the unified [`Document`] model.
pub(crate) fn read_pptx_document(
    bytes: &[u8],
    path: Option<&Path>,
    options: &ReadOptions,
    capabilities: FormatCapabilities,
) -> OfficeResult<Document> {
    let pkg = ZipPackage::parse(bytes, &capabilities.limits)?;
    let index = index_package(&pkg)?;
    let total_slides = index.slides.len();

    let (start_idx, end_idx_exclusive, mut truncated) =
        resolve_slide_window(total_slides, options)?;
    let mut diagnostics = Vec::new();
    if truncated {
        diagnostics.push(Diagnostic::info(
            "pptx_read_truncated",
            format!(
                "Returning slides {start_idx}..{end_idx_exclusive} of {total_slides} total slides."
            ),
        ));
    }

    let mut metadata =
        parse_core_metadata(&pkg, index.core_props_part.as_deref(), bytes, total_slides)?;
    let mut slides = Vec::with_capacity(end_idx_exclusive.saturating_sub(start_idx));
    let mut word_count = 0usize;

    for slide_ref in &index.slides[start_idx..end_idx_exclusive] {
        let slide_xml = pkg.part_utf8(&slide_ref.slide_part)?.ok_or_else(|| {
            OfficeError::malformed(
                FormatKind::Pptx,
                format!("Missing slide part '{}'", slide_ref.slide_part),
            )
        })?;
        let slide_root = parse_xml(slide_xml, &slide_ref.slide_part)?;
        let (parsed_shapes, slide_diags) = parse_slide_shapes(&slide_root, slide_ref.slide_index);
        diagnostics.extend(slide_diags);

        let mut shapes = Vec::with_capacity(parsed_shapes.len());
        let mut title: Option<String> = None;

        for mut ps in parsed_shapes {
            if title.is_none() && ps.shape.kind == SlideShapeKind::Title {
                let candidate = ps.shape.paragraphs.join("\n");
                let trimmed = candidate.trim();
                if !trimmed.is_empty() {
                    title = Some(trimmed.to_owned());
                }
            }
            if let Some(max_chars) = options.max_chars_per_unit {
                for para in &mut ps.shape.paragraphs {
                    let (clipped, did_clip) = clip_preview(para, max_chars);
                    if did_clip {
                        *para = clipped;
                        truncated = true;
                        diagnostics.push(
                            Diagnostic::info(
                                "pptx_text_clipped",
                                format!("Clipped shape text to {max_chars} chars"),
                            )
                            .with_anchor(ps.shape.anchor.clone()),
                        );
                    }
                }
                if let Some(table) = &mut ps.shape.table {
                    for row in &mut table.rows {
                        for cell in &mut row.cells {
                            let (clipped, did_clip) = clip_preview(&cell.text, max_chars);
                            if did_clip {
                                cell.text = clipped;
                                truncated = true;
                                diagnostics.push(
                                    Diagnostic::info(
                                        "pptx_text_clipped",
                                        format!("Clipped table cell text to {max_chars} chars"),
                                    )
                                    .with_anchor(cell.anchor.clone()),
                                );
                            }
                        }
                    }
                }
            }

            for para in &ps.shape.paragraphs {
                word_count += para.split_whitespace().count();
            }
            if let Some(table) = &ps.shape.table {
                for row in &table.rows {
                    for cell in &row.cells {
                        word_count += cell.text.split_whitespace().count();
                    }
                }
            }
            shapes.push(ps.shape);
        }

        let notes = if options.include_notes {
            if let Some(notes_part) = &slide_ref.notes_part {
                if let Some(notes_xml) = pkg.part_utf8(notes_part)? {
                    let notes_root = parse_xml(notes_xml, notes_part)?;
                    if let Some(tb) = find_notes_body_tx_body(&notes_root) {
                        let (paras, _) = extract_tx_body_paragraphs(tb);
                        let joined = paras.join("\n");
                        if joined.is_empty() {
                            None
                        } else {
                            let final_notes = if let Some(max_chars) = options.max_chars_per_unit {
                                let (clipped, did_clip) = clip_preview(&joined, max_chars);
                                if did_clip {
                                    truncated = true;
                                    diagnostics.push(
                                        Diagnostic::info(
                                            "pptx_text_clipped",
                                            format!("Clipped speaker notes to {max_chars} chars"),
                                        )
                                        .with_anchor(
                                            Anchor::SlideNotes {
                                                slide_index: slide_ref.slide_index,
                                            },
                                        ),
                                    );
                                }
                                clipped
                            } else {
                                joined
                            };
                            word_count += final_notes.split_whitespace().count();
                            Some(final_notes)
                        }
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        let layout_name = read_layout_name(&pkg, slide_ref.layout_part.as_deref())?;
        slides.push(Slide {
            index: slide_ref.slide_index,
            title,
            shapes,
            notes,
            layout_name,
            source_part: Some(slide_ref.slide_part.clone()),
        });
    }

    metadata.word_count = Some(word_count);

    Ok(Document {
        format: FormatKind::Pptx,
        path: path.map(Path::to_path_buf),
        metadata,
        content: DocumentContent::Presentation { slides },
        truncated,
        diagnostics,
        capabilities,
    })
}

fn resolve_slide_window(
    total_slides: usize,
    options: &ReadOptions,
) -> OfficeResult<(usize, usize, bool)> {
    let (start, mut end_excl, mut truncated) = match options.slide_range {
        Some((s, e)) => {
            if s > e {
                return Err(OfficeError::invalid_operation(format!(
                    "Invalid slide_range ({s}, {e}): start must be <= end"
                ))
                .with_format(FormatKind::Pptx));
            }
            if total_slides == 0 {
                if s > 0 {
                    return Err(OfficeError::out_of_range(
                        FormatKind::Pptx,
                        format!("Slide index {s} is out of range for an empty presentation"),
                        0,
                        0,
                    ));
                }
                (0, 0, false)
            } else if s >= total_slides {
                return Err(OfficeError::out_of_range(
                    FormatKind::Pptx,
                    format!(
                        "Slide range start {s} exceeds last slide index {}",
                        total_slides - 1
                    ),
                    0,
                    total_slides - 1,
                ));
            } else {
                let end_clamped = e.saturating_add(1).min(total_slides);
                let partial = s > 0 || end_clamped < total_slides;
                (s, end_clamped, partial)
            }
        }
        None => (0, total_slides, false),
    };

    if let Some(max_items) = options.max_items {
        let capped = start.saturating_add(max_items);
        if capped < end_excl {
            end_excl = capped;
            truncated = true;
        }
    }

    Ok((start, end_excl, truncated))
}

fn extract_cnvpr(
    el: &XmlElement,
    nv_container_name: &str,
    fallback_seq: &mut usize,
) -> (String, Option<String>) {
    let cnvpr = el
        .find_child(nv_container_name)
        .and_then(|nv| nv.find_child("cNvPr"));
    let raw_id = cnvpr
        .and_then(|c| c.attr("id"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            let n = *fallback_seq;
            *fallback_seq += 1;
            n.to_string()
        });
    let name = cnvpr
        .and_then(|c| c.attr("name"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    (raw_id, name)
}

fn alloc_unique_id(prefix: &str, raw_id: &str, used_ids: &mut HashSet<String>) -> String {
    let base = format!("{prefix}_{raw_id}");
    if used_ids.insert(base.clone()) {
        return base;
    }
    let mut suffix = 2usize;
    loop {
        let candidate = format!("{base}_{suffix}");
        if used_ids.insert(candidate.clone()) {
            return candidate;
        }
        suffix += 1;
    }
}
