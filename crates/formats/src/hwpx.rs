//! HWPX (`.hwpx`) import and export: the text of a document, paragraph by paragraph.
//!
//! The format is KS X 6101:2024, "Open Word-Processor Markup Language (OWPML) document
//! structure": a ZIP package with a stored `mimetype` entry, a package description
//! (`Contents/content.hpf`), the shared definitions every paragraph refers to by id
//! (`Contents/header.xml`: fonts, character and paragraph shapes, styles) and one XML part per
//! section (`Contents/section0.xml`…) of paragraphs (`hp:p`) made of runs (`hp:run`) of text
//! (`hp:t`). Lengths are in 1/7200 inch, a hundredth of a point.
//!
//! What is kept, both ways: paragraphs, their text, line breaks, tabs, page and column breaks,
//! and the first section's page size and margins. Everything else is not written and not read
//! yet: character and paragraph formatting, lists (their labels are written as text), tables
//! (written and read as one paragraph per row, cells separated by tabs), pictures, headers,
//! footers and notes. A save in this format is therefore a copy, never the document's own file
//! (`.hwpx` is not among the formats `file.save` treats as keeping everything).
//!
//! The reader is lenient and never panics on hostile input: entries are read within a size
//! budget, XML within `craft-xml`'s limits, and nesting is depth-limited.

use craft_xml::{El, Node, Writer};
use craft_zip::{Archive, Compression, Limits};
use wordcraft_doc::para::{COLUMN_BREAK, LINE_BREAK, NBSP, OBJ, PAGE_BREAK};
use wordcraft_doc::{Document, Paragraph, SectionProps, para_block};

use crate::model::{FBlock, ListCounter, Para, from_doc};
use crate::to_shared;

/// The package's media type, the content of its `mimetype` entry.
pub const MIME: &str = "application/hwp+zip";

/// Most bytes one XML part may expand to.
const MAX_PART: u64 = 256 * 1024 * 1024;
/// Most bytes all the parts read from one package may expand to together.
const MAX_TOTAL: u64 = 1024 * 1024 * 1024;
/// Most section parts read from one package.
const MAX_SECTIONS: usize = 4096;
/// Deepest nesting of tables inside table cells that is still read or written as text.
const MAX_DEPTH: usize = 16;
/// Characters of the document's text kept in the package's plain-text preview.
const PREVIEW_CHARS: usize = 1024;
/// Length units in a point.
const UNITS_PER_PT: f32 = 100.0;
/// The largest page side read, points (Word's own limit is 22 inches).
const MAX_PAGE_PT: f32 = 14_400.0;
/// The font named for every script when the document names none.
const FALLBACK_FONT: &str = "Noto Sans KR";

const NS: &[(&str, &str)] = &[
    ("xmlns:ha", "http://www.hancom.co.kr/hwpml/2011/app"),
    ("xmlns:hp", "http://www.hancom.co.kr/hwpml/2011/paragraph"),
    ("xmlns:hs", "http://www.hancom.co.kr/hwpml/2011/section"),
    ("xmlns:hc", "http://www.hancom.co.kr/hwpml/2011/core"),
    ("xmlns:hh", "http://www.hancom.co.kr/hwpml/2011/head"),
    ("xmlns:hpf", "http://www.hancom.co.kr/schema/2011/hpf"),
    ("xmlns:dc", "http://purl.org/dc/elements/1.1/"),
    ("xmlns:opf", "http://www.idpf.org/2007/opf/"),
];
const PKG_NS: &str = "http://www.hancom.co.kr/hwpml/2016/meta/pkg#";

// ---------------------------------------------------------------------------------------------
// Export
// ---------------------------------------------------------------------------------------------

/// One paragraph of the written file.
#[derive(Debug, Default, PartialEq)]
struct OutPara {
    text: String,
    page_break: bool,
    column_break: bool,
}

/// A flow paragraph as the paragraphs written for it: a page or column break inside the text
/// ends one paragraph and starts the next on a new page or column.
fn push_para(text: &str, page_break_before: bool, out: &mut Vec<OutPara>) {
    let mut cur = OutPara { page_break: page_break_before, ..Default::default() };
    for c in text.chars() {
        match c {
            PAGE_BREAK | COLUMN_BREAK => {
                out.push(std::mem::take(&mut cur));
                cur.page_break = c == PAGE_BREAK;
                cur.column_break = c == COLUMN_BREAK;
            }
            OBJ | '\r' => {}
            c => cur.text.push(c),
        }
    }
    out.push(cur);
}

/// A cell's content on one line: its paragraphs separated by spaces, nested tables' cells too.
fn cell_text(blocks: &[FBlock], depth: usize) -> String {
    let mut parts: Vec<String> = Vec::new();
    for b in blocks {
        match b {
            FBlock::Para(p) => parts.push(p.shown_text()),
            FBlock::Table(t) if depth < MAX_DEPTH => {
                for row in &t.rows {
                    parts.extend(row.iter().filter(|c| !c.covered).map(|c| cell_text(&c.blocks, depth + 1)));
                }
            }
            FBlock::Table(_) => {}
        }
    }
    parts.retain(|p| !p.is_empty());
    parts.join(" ").replace([LINE_BREAK, '\t', '\r', PAGE_BREAK, COLUMN_BREAK], " ")
}

fn para_text(p: &Para, lists: &mut ListCounter) -> String {
    let mut line = String::new();
    match p.list {
        Some(li) => {
            line.push_str(&"\t".repeat(usize::from(li.level)));
            line.push_str(&lists.label(li));
            line.push(' ');
        }
        None => lists.reset(),
    }
    line.push_str(&p.shown_text());
    line
}

fn out_paras(blocks: &[FBlock]) -> Vec<OutPara> {
    let mut out = Vec::new();
    let mut lists = ListCounter::default();
    for b in blocks {
        match b {
            FBlock::Para(p) => push_para(&para_text(p, &mut lists), p.page_break, &mut out),
            FBlock::Table(t) => {
                lists.reset();
                for row in &t.rows {
                    let cells: Vec<String> = row.iter().map(|c| if c.covered { String::new() } else { cell_text(&c.blocks, 1) }).collect();
                    out.push(OutPara { text: cells.join("\t"), ..Default::default() });
                }
            }
        }
    }
    if out.is_empty() {
        out.push(OutPara::default());
    }
    out
}

/// A length in points as the format's units, within what a page can hold.
fn units(pt: f32) -> i64 {
    if pt.is_finite() { (f64::from(pt.clamp(0.0, MAX_PAGE_PT)) * f64::from(UNITS_PER_PT)).round() as i64 } else { 0 }
}

fn doc_writer(root: &str) -> Writer {
    let mut w = Writer::document();
    w.open(root, NS);
    w
}

fn version_xml() -> String {
    let mut w = Writer::document();
    w.tag("hv:HCFVersion")
        .attr("xmlns:hv", "http://www.hancom.co.kr/hwpml/2011/version")
        .attr("tagetApplication", "WORDPROCESSOR")
        .attr("major", 5)
        .attr("minor", 1)
        .attr("micro", 0)
        .attr("buildNumber", 1)
        .attr("os", 1)
        .attr("xmlVersion", "1.2")
        .attr("application", "WordCraft")
        .attr("appVersion", env!("CARGO_PKG_VERSION"))
        .empty();
    w.finish()
}

fn container_xml() -> String {
    let mut w = Writer::document();
    w.open(
        "ocf:container",
        &[("xmlns:ocf", "urn:oasis:names:tc:opendocument:xmlns:container"), ("xmlns:hpf", "http://www.hancom.co.kr/schema/2011/hpf")],
    );
    w.open("ocf:rootfiles", &[]);
    for (path, media) in [
        ("Contents/content.hpf", "application/hwpml-package+xml"),
        ("Preview/PrvText.txt", "text/plain"),
        ("META-INF/container.rdf", "application/rdf+xml"),
    ] {
        w.empty("ocf:rootfile", &[("full-path", path), ("media-type", media)]);
    }
    w.finish()
}

/// The package's part list as RDF. Each `hasPart` declares the package namespace on itself,
/// under the prefix `ns0`: the word processor most of these files are made for closes when it
/// opens a package whose `hasPart` takes the namespace from the root element instead.
fn container_rdf() -> String {
    let mut w = Writer::document();
    w.open("rdf:RDF", &[("xmlns:rdf", "http://www.w3.org/1999/02/22-rdf-syntax-ns#")]);
    for (part, kind) in [("Contents/header.xml", "HeaderFile"), ("Contents/section0.xml", "SectionFile")] {
        w.open("rdf:Description", &[("rdf:about", "")]);
        w.empty("ns0:hasPart", &[("xmlns:ns0", PKG_NS), ("rdf:resource", part)]);
        w.close();
        w.open("rdf:Description", &[("rdf:about", part)]);
        w.empty("rdf:type", &[("rdf:resource", &format!("{PKG_NS}{kind}"))]);
        w.close();
    }
    w.open("rdf:Description", &[("rdf:about", "")]);
    w.empty("rdf:type", &[("rdf:resource", &format!("{PKG_NS}Document"))]);
    w.finish()
}

fn manifest_xml() -> String {
    let mut w = Writer::document();
    w.empty("odf:manifest", &[("xmlns:odf", "urn:oasis:names:tc:opendocument:xmlns:manifest:1.0")]);
    w.finish()
}

fn settings_xml() -> String {
    let mut w = Writer::document();
    w.open("ha:HWPApplicationSetting", &[("xmlns:ha", "http://www.hancom.co.kr/hwpml/2011/app")]);
    w.empty("ha:CaretPosition", &[("listIDRef", "0"), ("paraIDRef", "0"), ("pos", "0")]);
    w.finish()
}

fn content_hpf(title: &str) -> String {
    let mut w = doc_writer("opf:package");
    w.open("opf:metadata", &[]);
    w.leaf("opf:title", &[], title);
    w.leaf("opf:language", &[], "ko");
    w.close();
    w.open("opf:manifest", &[]);
    for (id, href) in [("header", "Contents/header.xml"), ("section0", "Contents/section0.xml"), ("settings", "settings.xml")] {
        w.empty("opf:item", &[("id", id), ("href", href), ("media-type", "application/xml")]);
    }
    w.close();
    w.open("opf:spine", &[]);
    for id in ["header", "section0"] {
        w.empty("opf:itemref", &[("idref", id), ("linear", "yes")]);
    }
    w.finish()
}

/// The seven script groups a font and a character shape are given for.
const SCRIPTS: [&str; 7] = ["hangul", "latin", "hanja", "japanese", "other", "symbol", "user"];

/// `<name hangul="v" latin="v" …/>`: one value for every script.
fn per_script(w: &mut Writer, name: &str, value: &str) {
    let attrs: Vec<(&str, &str)> = SCRIPTS.iter().map(|s| (*s, value)).collect();
    w.empty(name, &attrs);
}

fn border_fill(w: &mut Writer, id: &str) {
    w.open("hh:borderFill", &[("id", id), ("threeD", "0"), ("shadow", "0"), ("centerLine", "NONE"), ("breakCellSeparateLine", "0")]);
    for diagonal in ["hh:slash", "hh:backSlash"] {
        w.empty(diagonal, &[("type", "NONE"), ("Crooked", "0"), ("isCounter", "0")]);
    }
    for side in ["hh:leftBorder", "hh:rightBorder", "hh:topBorder", "hh:bottomBorder"] {
        w.empty(side, &[("type", "NONE"), ("width", "0.1 mm"), ("color", "#000000")]);
    }
    w.empty("hh:diagonal", &[("type", "NONE"), ("width", "0.1 mm"), ("color", "#000000")]);
    w.close();
}

/// The shared definitions: one font, one character shape, one paragraph shape and one style,
/// which every paragraph and run of the section refers to as id 0.
fn header_xml(font: &str) -> String {
    let mut w = Writer::document();
    w.tag("hh:head").attrs(NS).attr("version", "1.2").attr("secCnt", 1).open();
    w.empty("hh:beginNum", &[("page", "1"), ("footnote", "1"), ("endnote", "1"), ("pic", "1"), ("tbl", "1"), ("equation", "1")]);
    w.open("hh:refList", &[]);

    w.open("hh:fontfaces", &[("itemCnt", "7")]);
    for script in SCRIPTS {
        w.open("hh:fontface", &[("lang", &script.to_ascii_uppercase()), ("fontCnt", "1")]);
        w.empty("hh:font", &[("id", "0"), ("face", font), ("type", "TTF"), ("isEmbedded", "0")]);
        w.close();
    }
    w.close();

    w.open("hh:borderFills", &[("itemCnt", "1")]);
    border_fill(&mut w, "1");
    w.close();

    w.open("hh:charProperties", &[("itemCnt", "1")]);
    w.open(
        "hh:charPr",
        &[
            ("id", "0"),
            ("height", "1000"),
            ("textColor", "#000000"),
            ("shadeColor", "none"),
            ("useFontSpace", "0"),
            ("useKerning", "0"),
            ("symMark", "NONE"),
            ("borderFillIDRef", "1"),
        ],
    );
    per_script(&mut w, "hh:fontRef", "0");
    per_script(&mut w, "hh:ratio", "100");
    per_script(&mut w, "hh:spacing", "0");
    per_script(&mut w, "hh:relSz", "100");
    per_script(&mut w, "hh:offset", "0");
    w.close();
    w.close();

    w.open("hh:tabProperties", &[("itemCnt", "1")]);
    w.empty("hh:tabPr", &[("id", "0"), ("autoTabLeft", "0"), ("autoTabRight", "0")]);
    w.close();

    w.open("hh:paraProperties", &[("itemCnt", "1")]);
    w.open(
        "hh:paraPr",
        &[
            ("id", "0"),
            ("tabPrIDRef", "0"),
            ("condense", "0"),
            ("fontLineHeight", "0"),
            ("snapToGrid", "0"),
            ("suppressLineNumbers", "0"),
            ("checked", "0"),
        ],
    );
    w.empty("hh:align", &[("horizontal", "LEFT"), ("vertical", "BASELINE")]);
    w.empty("hh:heading", &[("type", "NONE"), ("idRef", "0"), ("level", "0")]);
    w.empty(
        "hh:breakSetting",
        &[
            ("breakLatinWord", "KEEP_WORD"),
            ("breakNonLatinWord", "KEEP_WORD"),
            ("widowOrphan", "0"),
            ("keepWithNext", "0"),
            ("keepLines", "0"),
            ("pageBreakBefore", "0"),
            ("lineWrap", "BREAK"),
        ],
    );
    w.empty("hh:autoSpacing", &[("eAsianEng", "0"), ("eAsianNum", "0")]);
    w.open("hh:margin", &[]);
    for side in ["hc:intent", "hc:left", "hc:right", "hc:prev", "hc:next"] {
        w.empty(side, &[("value", "0"), ("unit", "HWPUNIT")]);
    }
    w.close();
    w.empty("hh:lineSpacing", &[("type", "PERCENT"), ("value", "160"), ("unit", "HWPUNIT")]);
    w.empty(
        "hh:border",
        &[
            ("borderFillIDRef", "1"),
            ("offsetLeft", "0"),
            ("offsetRight", "0"),
            ("offsetTop", "0"),
            ("offsetBottom", "0"),
            ("connect", "0"),
            ("ignoreMargin", "0"),
        ],
    );
    w.close();
    w.close();

    w.open("hh:styles", &[("itemCnt", "1")]);
    w.empty(
        "hh:style",
        &[
            ("id", "0"),
            ("type", "PARA"),
            ("name", "Normal"),
            ("engName", "Normal"),
            ("paraPrIDRef", "0"),
            ("charPrIDRef", "0"),
            ("nextStyleIDRef", "0"),
            ("langID", "1042"),
            ("lockForm", "0"),
        ],
    );
    w.close();
    w.close(); // refList

    w.open("hh:compatibleDocument", &[("targetProgram", "HWP201X")]);
    w.empty("hh:layoutCompatibility", &[]);
    w.close();
    w.open("hh:docOption", &[]);
    w.empty("hh:linkinfo", &[("path", ""), ("pageInherit", "0"), ("footnoteInherit", "0")]);
    w.finish()
}

fn note_pr(w: &mut Writer, name: &str, place: &str) {
    w.open(name, &[]);
    w.empty("hp:autoNumFormat", &[("type", "DIGIT"), ("userChar", ""), ("prefixChar", ""), ("suffixChar", ")"), ("supscript", "0")]);
    w.empty("hp:noteLine", &[("length", "-1"), ("type", "SOLID"), ("width", "0.1 mm"), ("color", "#000000")]);
    w.empty("hp:noteSpacing", &[("betweenNotes", "300"), ("belowLine", "600"), ("aboveLine", "900")]);
    w.empty("hp:numbering", &[("type", "CONTINUOUS"), ("newNum", "1")]);
    w.empty("hp:placement", &[("place", place), ("beneathText", "0")]);
    w.close();
}

/// The section's page setup, written inside the first run of its first paragraph. A page keeps
/// its portrait size and says with `landscape` when it is turned; the body starts below the top
/// margin and the header band, so the header band is what the document's top margin leaves
/// below the header's distance from the edge (the footer likewise).
fn sec_pr(w: &mut Writer, sec: &SectionProps) {
    let (short, long) = if sec.page_w <= sec.page_h { (sec.page_w, sec.page_h) } else { (sec.page_h, sec.page_w) };
    let turned = sec.page_w > sec.page_h;
    let top = sec.header.min(sec.margin_top).max(0.0);
    let bottom = sec.footer.min(sec.margin_bottom).max(0.0);
    w.open(
        "hp:secPr",
        &[
            ("id", ""),
            ("textDirection", "HORIZONTAL"),
            ("spaceColumns", "1134"),
            ("tabStop", "3600"),
            ("outlineShapeIDRef", "0"),
            ("memoShapeIDRef", "0"),
            ("textVerticalWidthHead", "0"),
            ("masterPageCnt", "0"),
        ],
    );
    w.empty("hp:grid", &[("lineGrid", "0"), ("charGrid", "0"), ("wonggojiFormat", "0")]);
    w.empty("hp:startNum", &[("pageStartsOn", "BOTH"), ("page", "0"), ("pic", "0"), ("tbl", "0"), ("equation", "0")]);
    w.empty(
        "hp:visibility",
        &[
            ("hideFirstHeader", "0"),
            ("hideFirstFooter", "0"),
            ("hideFirstMasterPage", "0"),
            ("border", "SHOW_ALL"),
            ("fill", "SHOW_ALL"),
            ("hideFirstPageNum", "0"),
            ("hideFirstEmptyLine", "0"),
            ("showLineNumber", "0"),
        ],
    );
    w.empty("hp:lineNumberShape", &[("restartType", "0"), ("countBy", "0"), ("distance", "0"), ("startNumber", "0")]);
    w.tag("hp:pagePr")
        .attr("landscape", if turned { "NARROWLY" } else { "WIDELY" })
        .attr("width", units(short))
        .attr("height", units(long))
        .attr("gutterType", "LEFT_ONLY")
        .open();
    w.tag("hp:margin")
        .attr("header", units(sec.margin_top - top))
        .attr("footer", units(sec.margin_bottom - bottom))
        .attr("gutter", units(sec.gutter))
        .attr("left", units(sec.margin_left))
        .attr("right", units(sec.margin_right))
        .attr("top", units(top))
        .attr("bottom", units(bottom))
        .empty();
    w.close();
    note_pr(w, "hp:footNotePr", "EACH_COLUMN");
    note_pr(w, "hp:endNotePr", "END_OF_DOCUMENT");
    for pages in ["BOTH", "EVEN", "ODD"] {
        w.open(
            "hp:pageBorderFill",
            &[
                ("type", pages),
                ("borderFillIDRef", "1"),
                ("textBorder", "PAPER"),
                ("headerInside", "0"),
                ("footerInside", "0"),
                ("fillArea", "PAPER"),
            ],
        );
        w.empty("hp:offset", &[("left", "1400"), ("right", "1400"), ("top", "1400"), ("bottom", "1400")]);
        w.close();
    }
    w.close();
    w.open("hp:ctrl", &[]);
    w.empty("hp:colPr", &[("id", ""), ("type", "NEWSPAPER"), ("layout", "LEFT"), ("colCount", "1"), ("sameSz", "1"), ("sameGap", "0")]);
    w.close();
}

/// `text` as the content of an `hp:t`: line breaks, tabs and no-break spaces are elements.
fn text_run(w: &mut Writer, text: &str) {
    w.open("hp:run", &[("charPrIDRef", "0")]);
    w.open("hp:t", &[]);
    let mut plain = String::new();
    for c in text.chars() {
        let el = match c {
            LINE_BREAK => "hp:lineBreak",
            '\t' => "hp:tab",
            NBSP => "hp:nbSpace",
            c => {
                plain.push(c);
                continue;
            }
        };
        w.text(&plain);
        plain.clear();
        w.empty(el, &[]);
    }
    w.text(&plain);
    w.close();
    w.close();
}

fn section_xml(paras: &[OutPara], sec: &SectionProps) -> String {
    let mut w = doc_writer("hs:sec");
    for (i, p) in paras.iter().enumerate() {
        w.open(
            "hp:p",
            &[
                ("id", "0"),
                ("paraPrIDRef", "0"),
                ("styleIDRef", "0"),
                ("pageBreak", if p.page_break { "1" } else { "0" }),
                ("columnBreak", if p.column_break { "1" } else { "0" }),
                ("merged", "0"),
            ],
        );
        if i == 0 {
            w.open("hp:run", &[("charPrIDRef", "0")]);
            sec_pr(&mut w, sec);
            w.close();
        }
        if !p.text.is_empty() {
            text_run(&mut w, &p.text);
        } else if i != 0 {
            w.empty("hp:run", &[("charPrIDRef", "0")]);
        }
        w.close();
    }
    w.finish()
}

fn preview(paras: &[OutPara]) -> String {
    let mut out = String::new();
    let mut left = PREVIEW_CHARS;
    for p in paras {
        if left == 0 {
            break;
        }
        out.extend(p.text.chars().take(left));
        left = left.saturating_sub(p.text.chars().count());
        out.push_str("\r\n");
    }
    out
}

/// The document as an HWPX package: its text, and its first section's page.
pub fn export(doc: &Document) -> Result<Vec<u8>, String> {
    let shared = to_shared(doc)?;
    let flow = from_doc(&shared);
    let paras = out_paras(&flow.blocks);
    let sec = doc.sections().first().map_or(&doc.last_section, |(_, s)| *s);
    let font = first_font(&flow.blocks).unwrap_or_else(|| FALLBACK_FONT.to_string());

    let mut zip = craft_zip::Writer::new();
    let mut add = |name: &str, data: &[u8], how: Compression| zip.add(name, data, how).map_err(|e| e.to_string());
    add("mimetype", MIME.as_bytes(), Compression::Stored)?;
    add("version.xml", version_xml().as_bytes(), Compression::Deflated)?;
    add("Contents/header.xml", header_xml(&font).as_bytes(), Compression::Deflated)?;
    add("Contents/section0.xml", section_xml(&paras, sec).as_bytes(), Compression::Deflated)?;
    add("Preview/PrvText.txt", preview(&paras).as_bytes(), Compression::Deflated)?;
    add("settings.xml", settings_xml().as_bytes(), Compression::Deflated)?;
    add("META-INF/container.rdf", container_rdf().as_bytes(), Compression::Deflated)?;
    add("Contents/content.hpf", content_hpf(&flow.meta.title).as_bytes(), Compression::Deflated)?;
    add("META-INF/container.xml", container_xml().as_bytes(), Compression::Deflated)?;
    add("META-INF/manifest.xml", manifest_xml().as_bytes(), Compression::Deflated)?;
    zip.finish().map_err(|e| e.to_string())
}

/// The font of the document's first text that names one.
fn first_font(blocks: &[FBlock]) -> Option<String> {
    use crate::model::Inline;
    blocks.iter().find_map(|b| match b {
        FBlock::Para(p) => p.inlines.iter().find_map(|i| match i {
            Inline::Text(_, f) => {
                f.font.as_deref().filter(|name| !name.is_empty() && !craft_wordmodel::symbol_fonts::is_symbol_font(name)).map(str::to_string)
            }
            _ => None,
        }),
        FBlock::Table(_) => None,
    })
}

// ---------------------------------------------------------------------------------------------
// Import
// ---------------------------------------------------------------------------------------------

/// Is `bytes` an HWPX package, by its stored `mimetype` entry?
pub fn is_hwpx(bytes: &[u8]) -> bool {
    craft_zip::stored_mimetype(bytes).is_some_and(|m| m.trim_ascii() == MIME.as_bytes())
}

fn read_xml(zip: &mut Archive<'_>, name: &str) -> Result<Option<El>, String> {
    let Some(bytes) = zip.read(name, MAX_PART).map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    craft_xml::Options::local().parse(&bytes).map(Some).map_err(|e| format!("{name}: {e}"))
}

/// The section parts in reading order: the package description's spine where it has one, else
/// `Contents/section0.xml`, `section1.xml`… for as long as they exist.
fn section_names(zip: &mut Archive<'_>) -> Result<Vec<String>, String> {
    let mut names = Vec::new();
    if let Some(pkg) = read_xml(zip, "Contents/content.hpf")? {
        let items: Vec<(&str, &str)> = pkg.find_all("item").filter_map(|i| Some((i.attr("id")?, i.attr("href")?))).collect();
        for itemref in pkg.find_all("itemref").take(MAX_SECTIONS) {
            let Some(href) = itemref.attr("idref").and_then(|id| items.iter().find(|(i, _)| *i == id)).map(|(_, href)| *href) else {
                continue;
            };
            let file = href.rsplit('/').next().unwrap_or(href);
            if !(file.starts_with("section") && file.ends_with(".xml")) {
                continue;
            }
            let rooted = format!("Contents/{file}");
            if zip.contains(href) {
                names.push(href.to_string());
            } else if zip.contains(&rooted) {
                names.push(rooted);
            }
        }
    }
    if names.is_empty() {
        names.extend((0..MAX_SECTIONS).map(|i| format!("Contents/section{i}.xml")).take_while(|n| zip.contains(n)));
    }
    Ok(names)
}

/// The text of an `hp:t`: its character data, with the elements that stand for characters.
fn t_text(t: &El, out: &mut String) {
    for n in &t.children {
        match n {
            Node::Text(s) | Node::CData(s) => out.extend(s.chars().filter(|c| !c.is_control())),
            Node::El(e) => match e.name.as_str() {
                "lineBreak" => out.push(LINE_BREAK),
                "tab" => out.push('\t'),
                "nbSpace" => out.push(NBSP),
                "fwSpace" => out.push('\u{3000}'),
                "hyphen" => out.push('-'),
                _ => {}
            },
            _ => {}
        }
    }
}

/// A table as text: one line per row, cells separated by tabs, a cell's paragraphs by spaces.
fn table_lines(tbl: &El, depth: usize, out: &mut Vec<String>) {
    for tr in tbl.children("tr") {
        let cells: Vec<String> = tr
            .children("tc")
            .map(|tc| {
                let mut lines = Vec::new();
                for p in tc.children("subList").flat_map(|l| l.children("p")) {
                    para_lines(p, depth + 1, &mut lines);
                }
                lines.retain(|l| !l.is_empty());
                lines.join(" ").replace([LINE_BREAK, '\t'], " ")
            })
            .collect();
        out.push(cells.join("\t"));
    }
}

/// An `hp:p` as lines of text: its own, then one per row of each table anchored in it.
fn para_lines(p: &El, depth: usize, out: &mut Vec<String>) {
    let mut text = String::new();
    let mut tables = Vec::new();
    for run in p.children("run") {
        for e in run.elements() {
            match e.name.as_str() {
                "t" => t_text(e, &mut text),
                "tbl" if depth < MAX_DEPTH => table_lines(e, depth, &mut tables),
                _ => {}
            }
        }
    }
    if !(text.is_empty() && !tables.is_empty()) {
        out.push(text);
    }
    out.append(&mut tables);
}

/// The page a section's `hp:pagePr` describes, over `base`. A size or margin the file does not
/// give, or gives outside what a page can be, keeps `base`'s.
fn page_of(sec_pr: &El, base: &SectionProps) -> SectionProps {
    let mut sec = base.clone();
    let Some(page) = sec_pr.child("pagePr") else {
        return sec;
    };
    let pt = |e: &El, name: &str| {
        e.attr_f64(name).map(|v| (v / f64::from(UNITS_PER_PT)) as f32).filter(|v| v.is_finite() && (0.0..=MAX_PAGE_PT).contains(v))
    };
    if let (Some(w), Some(h)) = (pt(page, "width"), pt(page, "height"))
        && w >= 72.0
        && h >= 72.0
    {
        let turned = page.attr("landscape") == Some("NARROWLY");
        (sec.page_w, sec.page_h) = if turned { (w.max(h), w.min(h)) } else { (w, h) };
        sec.landscape = sec.page_w > sec.page_h;
    }
    if let Some(m) = page.child("margin") {
        let (top, bottom) = (pt(m, "top").unwrap_or(0.0), pt(m, "bottom").unwrap_or(0.0));
        let fits = |a: Option<f32>, b: Option<f32>, room: f32| matches!((a, b), (Some(a), Some(b)) if a + b + 36.0 <= room);
        if fits(pt(m, "left"), pt(m, "right"), sec.page_w) {
            sec.margin_left = pt(m, "left").unwrap_or(sec.margin_left);
            sec.margin_right = pt(m, "right").unwrap_or(sec.margin_right);
        }
        let (body_top, body_bottom) = (pt(m, "header").map(|h| top + h), pt(m, "footer").map(|f| bottom + f));
        if fits(body_top, body_bottom, sec.page_h) {
            sec.margin_top = body_top.unwrap_or(sec.margin_top);
            sec.margin_bottom = body_bottom.unwrap_or(sec.margin_bottom);
            sec.header = top;
            sec.footer = bottom;
        }
        if let Some(g) = pt(m, "gutter").filter(|g| g + sec.margin_left + sec.margin_right + 36.0 <= sec.page_w) {
            sec.gutter = g;
        }
    }
    sec
}

fn flag(e: &El, name: &str) -> bool {
    matches!(e.attr(name), Some("1" | "true"))
}

/// Opens an HWPX package as a document of its text, on the first section's page.
pub fn import(bytes: &[u8]) -> Result<Document, String> {
    import_on(bytes, &SectionProps::default())
}

/// [`import`], with `page` for whatever the file's page setup leaves out.
pub fn import_on(bytes: &[u8], page: &SectionProps) -> Result<Document, String> {
    let mut zip = Archive::open(bytes, Limits { max_entries: crate::MAX_ZIP_ENTRIES, max_total_bytes: MAX_TOTAL }).map_err(|e| e.to_string())?;
    let names = section_names(&mut zip)?;
    if names.is_empty() {
        return Err("not an HWPX document: the package has no section part".to_string());
    }
    let mut doc = Document::new();
    doc.last_section = page.clone();
    doc.body.clear();
    let mut page_read = false;
    for name in &names {
        let Some(sec) = read_xml(&mut zip, name)? else {
            continue;
        };
        if sec.name != "sec" {
            return Err(format!("{name}: not an HWPX section"));
        }
        for p in sec.children("p") {
            if !page_read && let Some(sp) = p.children("run").find_map(|r| r.child("secPr")) {
                doc.last_section = page_of(sp, page);
                page_read = true;
            }
            let mut lines = Vec::new();
            para_lines(p, 0, &mut lines);
            let (mut page_break, column_break) = (flag(p, "pageBreak"), flag(p, "columnBreak"));
            for (i, mut line) in lines.into_iter().enumerate() {
                if i == 0 && column_break && !doc.body.is_empty() {
                    line.insert(0, COLUMN_BREAK);
                }
                let mut para = Paragraph::with_text(&line, Default::default());
                if std::mem::take(&mut page_break) && !doc.body.is_empty() {
                    para.props.page_break_before = Some(true);
                }
                doc.body.push(para_block(para));
            }
        }
    }
    Ok(doc)
}

#[cfg(test)]
mod tests;
