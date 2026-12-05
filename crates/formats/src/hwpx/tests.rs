use std::sync::Arc;

use wordcraft_doc::para::{LINE_BREAK, NBSP, PAGE_BREAK};
use wordcraft_doc::{Block, CharProps, Document, Paragraph, SectionProps, Table, para_block};

use super::{MIME, export, import, is_hwpx};

fn doc_of(lines: &[&str]) -> Document {
    let mut doc = Document::new();
    doc.body = lines.iter().map(|l| para_block(Paragraph::with_text(l, CharProps::default()))).collect();
    doc
}

fn texts(doc: &Document) -> Vec<String> {
    doc.body.iter().filter_map(|b| b.as_para().map(|p| p.text.clone())).collect()
}

/// A package with `section` as its only section part, the way another writer may spell it.
fn package(parts: &[(&str, &str)]) -> Vec<u8> {
    let mut zip = craft_zip::Writer::new();
    zip.add("mimetype", MIME.as_bytes(), craft_zip::Compression::Stored).unwrap();
    for (name, xml) in parts {
        zip.add(name, xml.as_bytes(), craft_zip::Compression::Deflated).unwrap();
    }
    zip.finish().unwrap()
}

#[test]
fn text_survives_a_save_and_open() {
    let first = format!("한글과 English, 12345 & <tag> \"quoted\"{LINE_BREAK}second line\tafter a tab{NBSP}kept");
    let lines = [first.as_str(), "", "  spaces kept  ", "漢字 ① ℃"];
    let bytes = export(&doc_of(&lines)).unwrap();
    assert!(is_hwpx(&bytes), "the package starts with its stored media type");
    assert_eq!(texts(&import(&bytes).unwrap()), lines);
}

#[test]
fn a_page_break_starts_the_next_paragraph_on_a_new_page() {
    let doc = doc_of(&[&format!("before{PAGE_BREAK}after"), "last"]);
    let opened = import(&export(&doc).unwrap()).unwrap();
    assert_eq!(texts(&opened), ["before", "after", "last"]);
    let breaks: Vec<bool> = opened.body.iter().map(|b| b.as_para().is_some_and(|p| p.props.page_break_before == Some(true))).collect();
    assert_eq!(breaks, [false, true, false]);
    // Saved again, the break is where it was.
    let again = import(&export(&opened).unwrap()).unwrap();
    assert_eq!(texts(&again), texts(&opened));
    assert!(again.body[1].as_para().is_some_and(|p| p.props.page_break_before == Some(true)));
}

#[test]
fn the_page_and_its_margins_survive() {
    let mut doc = doc_of(&["text"]);
    let page = SectionProps {
        page_w: 841.9,
        page_h: 595.3,
        landscape: true,
        margin_top: 90.0,
        margin_bottom: 60.0,
        margin_left: 50.0,
        margin_right: 40.0,
        header: 30.0,
        footer: 20.0,
        ..Default::default()
    };
    doc.last_section = page.clone();
    let got = import(&export(&doc).unwrap()).unwrap().last_section;
    for (name, a, b) in [
        ("width", got.page_w, page.page_w),
        ("height", got.page_h, page.page_h),
        ("top", got.margin_top, page.margin_top),
        ("bottom", got.margin_bottom, page.margin_bottom),
        ("left", got.margin_left, page.margin_left),
        ("right", got.margin_right, page.margin_right),
        ("header", got.header, page.header),
        ("footer", got.footer, page.footer),
    ] {
        assert!((a - b).abs() < 0.02, "{name}: {a} is not {b}");
    }
    assert!(got.landscape);
}

#[test]
fn a_table_is_written_as_a_line_per_row() {
    let mut table = Table::new(2, 2, 200.0);
    let cell = |t: &str| vec![para_block(Paragraph::with_text(t, CharProps::default()))];
    table.rows[0].cells[0].blocks = cell("a");
    table.rows[0].cells[1].blocks = cell("b");
    table.rows[1].cells[0].blocks = cell("c");
    table.rows[1].cells[1].blocks = cell("d");
    let mut doc = doc_of(&["above"]);
    doc.body.push(Arc::new(Block::Table(table)));
    doc.body.push(para_block(Paragraph::with_text("below", CharProps::default())));
    assert_eq!(texts(&import(&export(&doc).unwrap()).unwrap()), ["above", "a\tb", "c\td", "below"]);
}

#[test]
fn another_writers_package_is_read() {
    // Other prefixes, a second section named first in the spine, a table anchored in a paragraph,
    // a full-width space, and page setup in hundredths of a point.
    let hpf = r#"<package xmlns="http://www.idpf.org/2007/opf/"><manifest>
        <item id="s0" href="Contents/section0.xml"/><item id="s1" href="Contents/section1.xml"/><item id="h" href="Contents/header.xml"/>
        </manifest><spine><itemref idref="h"/><itemref idref="s1"/><itemref idref="s0"/></spine></package>"#;
    let s1 = r#"<x:sec xmlns:x="http://www.hancom.co.kr/hwpml/2011/section" xmlns:y="http://www.hancom.co.kr/hwpml/2011/paragraph">
        <y:p><y:run><y:secPr><y:pagePr landscape="WIDELY" width="59530" height="84190"><y:margin header="4000" footer="3000" left="7000" right="6000" top="2000" bottom="1000"/></y:pagePr></y:secPr></y:run>
        <y:run><y:t>first<y:fwSpace/>part</y:t></y:run><y:run><y:t> joined</y:t></y:run></y:p>
        <y:p><y:run><y:tbl><y:tr><y:tc><y:subList><y:p><y:run><y:t>r1c1</y:t></y:run></y:p></y:subList></y:tc>
        <y:tc><y:subList><y:p><y:run><y:t>r1c2</y:t></y:run></y:p></y:subList></y:tc></y:tr></y:tbl></y:run></y:p></x:sec>"#;
    let s0 = r#"<sec><p pageBreak="1"><run><t>second section</t></run></p></sec>"#;
    let doc = import(&package(&[("Contents/content.hpf", hpf), ("Contents/section0.xml", s0), ("Contents/section1.xml", s1)])).unwrap();
    assert_eq!(texts(&doc), ["first\u{3000}part joined", "r1c1\tr1c2", "second section"]);
    assert!(doc.body[2].as_para().is_some_and(|p| p.props.page_break_before == Some(true)));
    let page = &doc.last_section;
    assert!((page.page_w - 595.3).abs() < 0.01 && (page.page_h - 841.9).abs() < 0.01);
    assert!((page.margin_top - 60.0).abs() < 0.01 && (page.header - 20.0).abs() < 0.01, "the body starts below the top margin and the header band");
    assert!((page.margin_left - 70.0).abs() < 0.01 && (page.margin_bottom - 40.0).abs() < 0.01);
}

#[test]
fn a_package_without_its_description_is_read_by_part_name() {
    let doc = import(&package(&[("Contents/section0.xml", "<sec><p><run><t>only</t></run></p></sec>")])).unwrap();
    assert_eq!(texts(&doc), ["only"]);
}

#[test]
fn what_is_not_a_document_is_an_error() {
    assert!(import(b"not a zip").is_err());
    assert!(import(&package(&[("Contents/other.xml", "<a/>")])).is_err(), "no section part");
    assert!(import(&package(&[("Contents/section0.xml", "<html/>")])).is_err(), "a section part that is not a section");
}

#[test]
fn hostile_sections_do_not_panic() {
    // A table nested far deeper than is read, and page numbers no page can have.
    let mut deep =
        String::from("<sec><p><run><secPr><pagePr width=\"-1\" height=\"1e99\"><margin left=\"nan\" right=\"9e9\" top=\"-5\"/></pagePr></secPr>");
    for _ in 0..40 {
        deep.push_str("<tbl><tr><tc><subList><p><run><t>x</t>");
    }
    for _ in 0..40 {
        deep.push_str("</run></p></subList></tc></tr></tbl>");
    }
    deep.push_str("</run></p></sec>");
    let doc = import(&package(&[("Contents/section0.xml", &deep)])).unwrap();
    assert_eq!(doc.last_section.page_w, SectionProps::default().page_w, "an impossible page keeps the default");
    assert!(!doc.body.is_empty());
}

#[test]
fn each_part_link_declares_its_own_namespace() {
    // The commonest reader of these files closes on a package whose part links rely on a
    // namespace declared on the root, so every `hasPart` carries the declaration itself.
    let bytes = export(&doc_of(&["x"])).unwrap();
    let mut zip = craft_zip::Archive::open(&bytes, craft_zip::Limits { max_entries: 64, max_total_bytes: 1 << 24 }).unwrap();
    let rdf = String::from_utf8(zip.read("META-INF/container.rdf", 1 << 20).unwrap().unwrap()).unwrap();
    let links: Vec<&str> = rdf.split('<').filter(|t| t.contains(":hasPart ")).collect();
    assert_eq!(links.len(), 2, "a link to the header part and one to the section part");
    for link in links {
        assert!(link.contains("xmlns:") && link.contains(super::PKG_NS), "{link}");
    }
    assert!(!rdf.split('>').next().unwrap_or("").contains(super::PKG_NS), "the root does not declare it");
}
