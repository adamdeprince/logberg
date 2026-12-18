//! Lay out the same restricted document markup used by the public reader.
//! No network requests, browser, external fonts or user-supplied PDF operations.
use super::*;
use lopdf::ObjectId;
use roxmltree::Node;
use url::Url;

const LEFT: f32 = 43.;
const WIDTH: f32 = 509.;
const TOP: f32 = 790.;
const BOTTOM: f32 = 48.;

#[derive(Clone, Copy, Default, PartialEq)]
struct Style<'a> {
    bold: bool,
    italic: bool,
    code: bool,
    href: Option<&'a str>,
}
#[derive(Default)]
struct Line<'a> {
    runs: Vec<(Style<'a>, String, f32)>,
    width: f32,
}
impl<'a> Line<'a> {
    fn append(&mut self, style: Style<'a>, text: &str, width: f32) {
        if let Some((last, part, advance)) = self.runs.last_mut()
            && *last == style
        {
            part.push_str(text);
            *advance += width;
        } else {
            self.runs.push((style, text.into(), width));
        }
        self.width += width;
    }
}

struct Sheet {
    page: ObjectId,
    section: ObjectId,
    content: Vec<u8>,
    parents: Vec<Object>,
    links: Vec<Object>,
    y: f32,
}

struct Guide<'a> {
    report: &'a mut PdfReport,
    base: Url,
    sheet: Sheet,
}

impl PdfReport {
    pub(super) fn guide(
        &mut self,
        value: &Value,
        lang: &str,
        default: &str,
        title: &str,
        date: &str,
        origin: &str,
    ) -> Result<bool> {
        let Some((text, actual)) =
            model::localized_field(&value["accessibility"]["transcription"], lang, default)
        else {
            return Ok(false);
        };
        let Some(map) = value["markdown_transcripts"].get(actual) else {
            return Ok(false);
        };
        let links = serde_json::from_value(map.clone())?;
        let Some(html) = crate::public::transcript::markdown(text, &links, lang) else {
            return Ok(false);
        };
        let xml = format!("<body>{}</body>", html.replace("<br>", "<br/>"));
        let Ok(doc) = roxmltree::Document::parse(&xml) else {
            return Ok(false);
        };
        self.flush_page()?;
        let first = self.pages.is_empty();
        let sheet = self.sheet();
        let mut guide = Guide {
            report: self,
            base: Url::parse(origin)?,
            sheet,
        };
        let root = guide.sheet.section;
        if first {
            let collection = guide.report.title.clone();
            guide.paragraph(
                root,
                "H1",
                22.,
                0.,
                [(Style::default(), collection.as_str())],
            )?;
        }
        let original = value["original"].as_str().context("Missing document URL")?;
        let link = format!("{origin}{original}");
        guide.paragraph(
            root,
            "P",
            9.,
            0.,
            [
                (
                    Style {
                        bold: true,
                        ..Default::default()
                    },
                    title,
                ),
                (Style::default(), "   "),
                (Style::default(), date),
                (Style::default(), "   "),
                (
                    Style {
                        href: Some(&link),
                        ..Default::default()
                    },
                    &link,
                ),
            ],
        )?;
        let body = guide.element(root, "Sect")?;
        guide
            .report
            .pdf
            .get_dictionary_mut(body)?
            .set("Lang", Object::string_literal(actual));
        for node in doc.root_element().children().filter(Node::is_element) {
            match node.tag_name().name() {
                "ol" => {
                    let list = guide.element(body, "L")?;
                    for (i, item) in node.children().filter(Node::is_element).enumerate() {
                        let number = format!("{}.  ", i + 1);
                        guide.paragraph(
                            list,
                            "LI",
                            10.5,
                            12.,
                            std::iter::once((
                                Style {
                                    bold: true,
                                    ..Default::default()
                                },
                                number.as_str(),
                            ))
                            .chain(spans(item)),
                        )?;
                    }
                }
                "table" => guide.table(body, node)?,
                tag => {
                    let (role, size) = match tag {
                        "h2" => ("H2", 19.),
                        "h3" => ("H3", 15.),
                        "h4" => ("H4", 13.),
                        "h5" => ("H5", 12.),
                        "h6" => ("H6", 11.),
                        "pre" => ("Code", 9.5),
                        _ => ("P", 10.5),
                    };
                    guide.paragraph(body, role, size, 0., spans(node))?;
                }
            }
        }
        guide.finish_page()?;
        Ok(true)
    }

    fn sheet(&mut self) -> Sheet {
        let section = self.pdf.add_object(
            dictionary! {"Type"=>"StructElem","S"=>"Sect","P"=>self.tree,"K"=>Vec::<Object>::new()},
        );
        self.sections.push(section.into());
        Sheet {
            page: self.pdf.new_object_id(),
            section,
            content: Vec::new(),
            parents: Vec::new(),
            links: Vec::new(),
            y: TOP,
        }
    }
}

fn spans<'a>(node: Node<'a, '_>) -> impl Iterator<Item = (Style<'a>, &'a str)> {
    node.descendants().filter_map(|n| {
        if n.has_tag_name("br") {
            return Some((Style::default(), "\n"));
        }
        if !n.is_text() {
            return None;
        }
        let mut style = Style::default();
        for el in n.ancestors() {
            match el.tag_name().name() {
                "strong" | "th" => style.bold = true,
                "em" => style.italic = true,
                "code" => style.code = true,
                "a" => style.href = el.attribute("href"),
                _ => {}
            }
        }
        Some((style, n.text()?))
    })
}

impl Guide<'_> {
    fn element(&mut self, parent: ObjectId, role: &str) -> Result<ObjectId> {
        let id = self.report.pdf.add_object(
            dictionary! {"Type"=>"StructElem","S"=>role,"P"=>parent,"K"=>Vec::<Object>::new()},
        );
        self.child(parent, id.into())?;
        Ok(id)
    }

    fn child(&mut self, parent: ObjectId, child: Object) -> Result<()> {
        self.report
            .pdf
            .get_dictionary_mut(parent)?
            .get_mut(b"K")?
            .as_array_mut()?
            .push(child);
        Ok(())
    }

    fn finish_page(&mut self) -> Result<()> {
        let s = &mut self.sheet;
        self.report.add_page(
            s.page,
            std::mem::take(&mut s.content),
            std::mem::take(&mut s.parents),
            std::mem::take(&mut s.links),
        )
    }

    fn space(&mut self, height: f32) -> Result<()> {
        if self.sheet.y - height < BOTTOM {
            self.finish_page()?;
            self.sheet.page = self.report.pdf.new_object_id();
            self.sheet.y = TOP;
        }
        Ok(())
    }

    fn wrap<'a>(
        &self,
        spans: impl IntoIterator<Item = (Style<'a>, &'a str)>,
        size: f32,
        width: f32,
    ) -> Vec<Line<'a>> {
        let face = &self.report.face;
        let advance = |c| {
            face.glyph_hor_advance(face.glyph_index(c).unwrap_or(ttf_parser::GlyphId(0)))
                .unwrap_or(0) as f32
                * size
                / face.units_per_em() as f32
        };
        let mut lines = Vec::new();
        let mut line = Line::default();
        for (style, text) in spans {
            for word in text.split_inclusive([' ', '\n', '\t']) {
                let part = word.trim_end_matches('\n');
                let part = part.replace('\t', "    ");
                let w = part.chars().map(advance).sum::<f32>();
                if line.width > 0. && line.width + w > width {
                    lines.push(std::mem::take(&mut line));
                }
                if w > width {
                    for c in part.chars() {
                        let n = advance(c);
                        if line.width > 0. && line.width + n > width {
                            lines.push(std::mem::take(&mut line));
                        }
                        line.append(style, &c.to_string(), n);
                    }
                } else if !part.is_empty() {
                    line.append(style, &part, w);
                }
                if word.ends_with('\n') {
                    lines.push(std::mem::take(&mut line));
                }
            }
        }
        if !line.runs.is_empty() {
            lines.push(line);
        }
        lines
    }

    fn paragraph<'a>(
        &mut self,
        parent: ObjectId,
        role: &str,
        size: f32,
        indent: f32,
        spans: impl IntoIterator<Item = (Style<'a>, &'a str)>,
    ) -> Result<()> {
        let heading = role.starts_with('H');
        let code = role == "Code";
        let inset = if code { 9. } else { indent };
        let lines = self.wrap(spans, size, WIDTH - inset * 2.);
        let height = size * 1.45;
        if heading || code {
            self.sheet.y -= 6.;
            self.space((lines.len() as f32 * height + 32.).min(TOP - BOTTOM))?;
        }
        let block = self.element(parent, role)?;
        for line in lines {
            self.space(height)?;
            if code {
                writeln!(
                    self.sheet.content,
                    "/Artifact BMC q .94 .96 .97 rg {LEFT} {} {WIDTH} {height} re f .2 .36 .46 rg {LEFT} {} 2 {height} re f Q EMC",
                    self.sheet.y - height,
                    self.sheet.y - height
                )?;
            }
            self.draw(block, &line, LEFT + inset, size, heading)?;
            self.sheet.y -= height;
        }
        self.sheet.y += if heading { -5. } else { -8. };
        Ok(())
    }

    fn table(&mut self, parent: ObjectId, node: Node<'_, '_>) -> Result<()> {
        let table = self.element(parent, "Table")?;
        for row in node.descendants().filter(|n| n.has_tag_name("tr")) {
            let cells = row.children().filter(Node::is_element).collect::<Vec<_>>();
            if cells.is_empty() {
                continue;
            }
            let tr = self.element(table, "TR")?;
            let header = cells[0].has_tag_name("th");
            // When even short words would not fit side-by-side, stack
            // the cells in reading order within the same tagged row.
            if WIDTH / (cells.len() as f32) < 10. + 5. * 9.5 {
                for cell in cells {
                    self.paragraph(tr, if header { "TH" } else { "TD" }, 9.5, 5., spans(cell))?;
                }
                continue;
            }
            let mut columns = Vec::new();
            let mut x = LEFT;
            for (i, cell) in cells.iter().enumerate() {
                let width = if cells.len() == 2 {
                    if i == 0 { WIDTH * 0.33 } else { WIDTH * 0.67 }
                } else {
                    WIDTH / cells.len() as f32
                };
                let id = self.element(tr, if header { "TH" } else { "TD" })?;
                columns.push((id, x + 5., self.wrap(spans(*cell), 9.5, width - 10.)));
                x += width;
            }
            let rows = columns
                .iter()
                .map(|(_, _, v)| v.len())
                .max()
                .unwrap_or(0)
                .max(1);
            self.space((rows as f32 * 14. + 8. + if header { 28. } else { 0. }).min(TOP - BOTTOM))?;
            self.sheet.y -= 4.;
            for i in 0..rows {
                self.space(14.)?;
                if header {
                    writeln!(
                        self.sheet.content,
                        "/Artifact BMC q .88 .92 .95 rg {LEFT} {} {WIDTH} 14 re f Q EMC",
                        self.sheet.y - 14.
                    )?;
                }
                for (id, x, lines) in &columns {
                    if let Some(line) = lines.get(i) {
                        self.draw(*id, line, *x, 9.5, false)?;
                    }
                }
                self.sheet.y -= 14.;
            }
            self.sheet.y -= 4.;
            writeln!(
                self.sheet.content,
                "/Artifact BMC q .73 G .5 w {LEFT} {} m 552 {} l S Q EMC",
                self.sheet.y, self.sheet.y
            )?;
        }
        self.sheet.y -= 9.;
        Ok(())
    }

    fn draw(
        &mut self,
        parent: ObjectId,
        line: &Line<'_>,
        mut x: f32,
        size: f32,
        heading: bool,
    ) -> Result<()> {
        let page = self.sheet.page;
        let y = self.sheet.y - size * 1.08;
        for (style, text, width) in &line.runs {
            let end = x + width;
            let target = if let Some(href) = style.href {
                let url = self.base.join(href)?;
                ensure!(matches!(url.scheme(), "https" | "http"), "Invalid link");
                let link = self.element(parent, "Link")?;
                let index = i64::try_from(self.report.parents.len() / 2)?;
                let annotation = self.report.pdf.add_object(dictionary! {
                    "Type"=>"Annot","Subtype"=>"Link","P"=>page,"StructParent"=>index,
                    "Rect"=>vec![x.into(),(y-3.).into(),end.into(),(y+size).into()],
                    "Border"=>vec![0.into(),0.into(),0.into()],"Contents"=>unicode(text),
                    "A"=>dictionary!{"S"=>"URI","URI"=>Object::string_literal(url.as_str())}
                });
                self.sheet.links.push(annotation.into());
                self.report.parents.extend([index.into(), link.into()]);
                self.child(
                    link,
                    dictionary! {"Type"=>"OBJR","Pg"=>page,"Obj"=>annotation}.into(),
                )?;
                writeln!(
                    self.sheet.content,
                    "/Artifact BMC q .1 .32 .5 RG .5 w {x} {} m {end} {} l S Q EMC",
                    y - 1.5,
                    y - 1.5
                )?;
                link
            } else {
                parent
            };
            let mcid = i64::try_from(self.sheet.parents.len())?;
            self.child(
                target,
                dictionary! {"Type"=>"MCR","Pg"=>page,"MCID"=>mcid}.into(),
            )?;
            self.sheet.parents.push(target.into());
            let color = if style.href.is_some() {
                ".05 .28 .46"
            } else if style.code {
                ".46 .18 .12"
            } else if heading {
                ".1 .18 .29"
            } else {
                ".12 .16 .17"
            };
            let mode = if style.bold || heading { 2 } else { 0 };
            let shear = if style.italic { 0.2 } else { 0. };
            let mut glyphs = String::new();
            for c in text.chars() {
                use std::fmt::Write as _;
                let glyph = self
                    .report
                    .face
                    .glyph_index(c)
                    .unwrap_or(ttf_parser::GlyphId(0))
                    .0;
                self.report.glyphs.entry(glyph).or_insert(c);
                write!(glyphs, "{glyph:04X}")?;
            }
            let Object::String(actual, _) = unicode(text) else {
                unreachable!()
            };
            writeln!(
                self.sheet.content,
                "q {color} rg {color} RG {} w BT /F1 {size} Tf {mode} Tr 1 0 {shear} 1 {x} {y} Tm /Span <</MCID {mcid} /ActualText <{}>>> BDC <{glyphs}> Tj EMC ET Q",
                size * 0.028,
                hex::encode(actual)
            )?;
            x = end;
        }
        Ok(())
    }
}
