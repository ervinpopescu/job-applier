use crate::public_cv::PublicCv;
use anyhow::Result;
use printpdf::*;
use serde_json::Value;
use std::fs::{self, File};
use std::io::BufWriter;
use std::path::Path;

/// Replaces Unicode punctuation unsupported by Helvetica WinAnsi/Latin-1 with ASCII equivalents.
pub fn sanitize_text(input: &str) -> String {
    let replaced = input
        .replace('\u{2013}', "-")
        .replace('\u{2014}', "--")
        .replace(['\u{2018}', '\u{2019}'], "'")
        .replace(['\u{201c}', '\u{201d}'], "\"")
        .replace('\u{2022}', "-")
        .replace('\u{00a0}', " ");

    replaced
        .chars()
        .map(|c| {
            let cp = c as u32;
            if (0x20..=0x7E).contains(&cp) || (0xA0..=0xFF).contains(&cp) || c == '\n' {
                c
            } else {
                '?'
            }
        })
        .collect()
}

fn wrap_lines(text: &str, max_width: usize, glyph_width: impl Fn(char) -> usize) -> Vec<String> {
    let mut lines = Vec::new();
    let space = glyph_width(' ');
    for para in text.split('\n') {
        let mut line = String::new();
        let mut width = 0;
        for word in para.split_whitespace() {
            let word_width: usize = word.chars().map(&glyph_width).sum();
            if !line.is_empty() && width + space + word_width > max_width {
                lines.push(std::mem::take(&mut line));
                width = 0;
            }
            if !line.is_empty() {
                line.push(' ');
                width += space;
            }
            if word_width <= max_width {
                line.push_str(word);
                width += word_width;
            } else {
                for c in word.chars() {
                    let advance = glyph_width(c);
                    if !line.is_empty() && width + advance > max_width {
                        lines.push(std::mem::take(&mut line));
                        width = 0;
                    }
                    line.push(c);
                    width += advance;
                }
            }
        }
        if !line.is_empty() {
            lines.push(line);
        }
    }
    lines
}

// Helvetica advances in 1/1000 em, in ASCII then Latin-1 code point order.
// Helvetica Oblique has the same advances as regular Helvetica.
fn helvetica_width(c: char, bold: bool) -> usize {
    const REGULAR: [u16; 191] = [
        278, 278, 355, 556, 556, 889, 667, 191, 333, 333, 389, 584, 278, 333, 278, 278, 556, 556,
        556, 556, 556, 556, 556, 556, 556, 556, 278, 278, 584, 584, 584, 556, 1015, 667, 667, 722,
        722, 667, 611, 778, 722, 278, 500, 667, 556, 833, 722, 778, 667, 778, 722, 667, 611, 722,
        667, 944, 667, 667, 611, 278, 278, 278, 469, 556, 333, 556, 556, 500, 556, 556, 278, 556,
        556, 222, 222, 500, 222, 833, 556, 556, 556, 556, 333, 500, 278, 556, 500, 722, 500, 500,
        500, 334, 260, 334, 584, 278, 333, 556, 556, 556, 556, 260, 556, 333, 737, 370, 556, 584,
        333, 737, 333, 400, 584, 333, 333, 333, 556, 537, 278, 333, 333, 365, 556, 834, 834, 834,
        611, 667, 667, 667, 667, 667, 667, 1000, 722, 667, 667, 667, 667, 278, 278, 278, 278, 722,
        722, 778, 778, 778, 778, 778, 584, 778, 722, 722, 722, 722, 667, 667, 611, 556, 556, 556,
        556, 556, 556, 889, 500, 556, 556, 556, 556, 278, 278, 278, 278, 556, 556, 556, 556, 556,
        556, 556, 584, 611, 556, 556, 556, 556, 500, 556, 500,
    ];
    const BOLD: [u16; 191] = [
        278, 333, 474, 556, 556, 889, 722, 238, 333, 333, 389, 584, 278, 333, 278, 278, 556, 556,
        556, 556, 556, 556, 556, 556, 556, 556, 333, 333, 584, 584, 584, 611, 975, 722, 722, 722,
        722, 667, 611, 778, 722, 278, 556, 722, 611, 833, 722, 778, 667, 778, 722, 667, 611, 722,
        667, 944, 667, 667, 611, 333, 278, 333, 584, 556, 333, 556, 611, 556, 611, 556, 333, 611,
        611, 278, 278, 556, 278, 889, 611, 611, 611, 611, 389, 556, 333, 611, 556, 778, 556, 556,
        500, 389, 280, 389, 584, 278, 333, 556, 556, 556, 556, 280, 556, 333, 737, 370, 556, 584,
        333, 737, 333, 400, 584, 333, 333, 333, 611, 556, 278, 333, 333, 365, 556, 834, 834, 834,
        611, 722, 722, 722, 722, 722, 722, 1000, 722, 667, 667, 667, 667, 278, 278, 278, 278, 722,
        722, 778, 778, 778, 778, 778, 584, 778, 722, 722, 722, 722, 667, 667, 611, 556, 556, 556,
        556, 556, 556, 889, 556, 556, 556, 556, 556, 278, 278, 278, 278, 611, 611, 611, 611, 611,
        611, 611, 584, 611, 611, 611, 611, 611, 556, 611, 556,
    ];
    let index = match c as usize {
        code @ 0x20..=0x7e => code - 0x20,
        code @ 0xa0..=0xff => code - 0xa0 + 95,
        _ => b'?' as usize - 0x20,
    };
    usize::from(if bold { BOLD[index] } else { REGULAR[index] })
}

struct PdfCursor {
    doc: PdfDocumentReference,
    page: PdfPageIndex,
    layer: PdfLayerIndex,
    y_mm: f32,
    page_num: usize,
    font_reg: IndirectFontRef,
    font_bold: IndirectFontRef,
    font_italic: IndirectFontRef,
}

impl PdfCursor {
    fn new(title: &str) -> Self {
        let (doc, page, layer) = PdfDocument::new(title, Mm(210.0), Mm(297.0), "Layer 1");
        let font_reg = doc.add_builtin_font(BuiltinFont::Helvetica).unwrap();
        let font_bold = doc.add_builtin_font(BuiltinFont::HelveticaBold).unwrap();
        let font_italic = doc.add_builtin_font(BuiltinFont::HelveticaOblique).unwrap();
        let mut cur = Self {
            doc,
            page,
            layer,
            y_mm: 282.0,
            page_num: 1,
            font_reg,
            font_bold,
            font_italic,
        };
        cur.draw_footer();
        cur
    }

    fn current_layer(&self) -> PdfLayerReference {
        self.doc.get_page(self.page).get_layer(self.layer)
    }

    fn draw_footer(&mut self) {
        let layer = self.current_layer();
        layer.use_text(
            format!("Page {}", self.page_num),
            8.0,
            Mm(98.0),
            Mm(10.0),
            &self.font_italic,
        );
    }

    fn ensure_space(&mut self, needed_mm: f32) {
        if self.y_mm - needed_mm < 18.0 {
            let (p, l) = self.doc.add_page(Mm(210.0), Mm(297.0), "Layer 1");
            self.page = p;
            self.layer = l;
            self.page_num += 1;
            self.y_mm = 282.0;
            self.draw_footer();
        }
    }

    fn write_line(
        &mut self,
        text: &str,
        size: f32,
        font: &IndirectFontRef,
        x_mm: f32,
        step_mm: f32,
    ) {
        self.ensure_space(step_mm);
        let clean = sanitize_text(text);
        self.current_layer()
            .use_text(clean, size, Mm(x_mm), Mm(self.y_mm), font);
        self.y_mm -= step_mm;
    }

    fn section_title(&mut self, title: &str) {
        self.y_mm -= 3.0;
        self.ensure_space(12.0);
        let font = self.font_bold.clone();
        self.write_line(&title.to_uppercase(), 12.0, &font, 12.0, 5.5);
        let line_y = self.y_mm + 3.5;
        let line = Line {
            points: vec![
                (Point::new(Mm(12.0), Mm(line_y)), false),
                (Point::new(Mm(198.0), Mm(line_y)), false),
            ],
            is_closed: false,
        };
        self.current_layer().set_outline_thickness(0.6);
        self.current_layer().add_line(line);
        self.y_mm -= 1.5;
    }

    fn write_wrapped(&mut self, text: &str, size: f32, x_mm: f32, max_chars: usize, step_mm: f32) {
        let font = self.font_reg.clone();
        for line in wrap_lines(&sanitize_text(text), max_chars, |_| 1) {
            self.write_line(&line, size, &font, x_mm, step_mm);
        }
    }

    fn write_public_text(
        &mut self,
        text: &str,
        size: f32,
        font: &IndirectFontRef,
        x_mm: f32,
        step_mm: f32,
        link: Option<&str>,
    ) {
        let max_width = ((198.0 - x_mm) * 72.0 / 25.4 / size * 1000.0) as usize;
        let bold = font == &self.font_bold;
        for line in wrap_lines(&sanitize_text(text), max_width, |c| {
            helvetica_width(c, bold)
        }) {
            self.ensure_space(step_mm);
            if let Some(url) = link {
                self.current_layer()
                    .add_link_annotation(LinkAnnotation::new(
                        Rect::new(
                            Mm(x_mm),
                            Mm(self.y_mm - 1.0),
                            Mm(198.0),
                            Mm(self.y_mm + 3.5),
                        ),
                        Some(BorderArray::Solid([0.0, 0.0, 0.0])),
                        None,
                        Actions::uri(url.to_owned()),
                        None,
                    ));
            }
            self.write_line(&line, size, font, x_mm, step_mm);
        }
    }
}

pub(super) fn render_public_pdf(cv: &PublicCv<'_>) -> Result<Vec<u8>> {
    let mut cur = PdfCursor::new(&sanitize_text(cv.name));
    let bold = cur.font_bold.clone();
    let regular = cur.font_reg.clone();
    let italic = cur.font_italic.clone();
    cur.write_public_text(cv.name, 16.0, &bold, 12.0, 7.0, None);
    cur.write_public_text(&cv.location, 10.0, &regular, 12.0, 4.5, None);
    for (label, url) in &cv.links {
        cur.write_public_text(
            &format!("{label} {url}"),
            10.0,
            &regular,
            12.0,
            4.5,
            Some(url.as_str()),
        );
    }
    for (section, entries) in &cv.sections {
        cur.ensure_space(19.0);
        cur.section_title(section);
        for entry in entries {
            cur.ensure_space(9.0);
            cur.write_public_text(&entry.title, 11.0, &bold, 12.0, 5.0, None);
            cur.write_public_text(entry.dates, 9.0, &italic, 12.0, 4.5, None);
            cur.write_public_text(&entry.text, 10.0, &regular, 12.0, 4.5, None);
            for bullet in &entry.bullets {
                cur.write_public_text(&format!("- {bullet}"), 10.0, &regular, 14.0, 4.5, None);
            }
            cur.y_mm -= 2.0;
        }
    }
    Ok(cur.doc.save_to_bytes()?)
}

/// Compiles structured resume JSON into a clean A4 PDF file.
pub fn generate_resume_pdf(data: &Value, output_path: &Path) -> Result<()> {
    if let Some(parent) = output_path.parent() {
        fs::create_dir_all(parent)?;
    }

    let name = data
        .pointer("/contact/name")
        .and_then(|v| v.as_str())
        .unwrap_or("Resume");
    let mut cur = PdfCursor::new(name);

    let font_bold = cur.font_bold.clone();
    let font_reg = cur.font_reg.clone();
    let font_italic = cur.font_italic.clone();

    // Header
    cur.write_line(name, 16.0, &font_bold, 12.0, 7.0);
    if let Some(contact) = data.get("contact").and_then(|v| v.as_object()) {
        for (label, key) in [
            ("Email: ", "email"),
            ("Phone: ", "phone"),
            ("LinkedIn: ", "linkedin"),
            ("GitHub: ", "github"),
            ("Location: ", "location"),
            ("Languages: ", "languages"),
        ] {
            if let Some(val) = contact.get(key).and_then(|v| v.as_str()) {
                if !val.trim().is_empty() {
                    cur.write_line(&format!("{label}{val}"), 9.5, &font_reg, 12.0, 4.5);
                }
            }
        }
    }

    // Summary
    if let Some(summary) = data.get("summary").and_then(|v| v.as_str()) {
        if !summary.trim().is_empty() {
            cur.section_title("Professional Summary");
            cur.write_wrapped(summary, 10.0, 12.0, 95, 4.8);
        }
    }

    // Experience
    if let Some(exp) = data.get("experience").and_then(|v| v.as_array()) {
        if !exp.is_empty() {
            cur.section_title("Experience");
            for item in exp {
                let role = item
                    .get("role")
                    .or_else(|| item.get("title"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let company = item.get("company").and_then(|v| v.as_str()).unwrap_or("");
                let dates = item
                    .get("dates")
                    .or_else(|| item.get("period"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                cur.write_line(&format!("{role} at {company}"), 10.5, &font_bold, 12.0, 4.8);
                if !dates.is_empty() {
                    cur.write_line(dates, 9.0, &font_italic, 12.0, 4.5);
                }
                if let Some(details) = item
                    .get("details")
                    .or_else(|| item.get("bullets"))
                    .and_then(|v| v.as_array())
                {
                    for d in details {
                        if let Some(s) = d.as_str() {
                            cur.write_wrapped(&format!("- {s}"), 9.5, 14.0, 92, 4.5);
                        }
                    }
                }
                cur.y_mm -= 2.0;
            }
        }
    }

    // Projects
    if let Some(projects) = data.get("projects").and_then(|v| v.as_array()) {
        if !projects.is_empty() {
            cur.section_title("Projects");
            for item in projects {
                let title = item
                    .get("name")
                    .or_else(|| item.get("title"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                cur.write_line(title, 10.5, &font_bold, 12.0, 4.8);
                if let Some(desc) = item.get("description").and_then(|v| v.as_str()) {
                    cur.write_wrapped(desc, 9.5, 14.0, 92, 4.5);
                }
                if let Some(details) = item.get("details").and_then(|v| v.as_array()) {
                    for d in details {
                        if let Some(s) = d.as_str() {
                            cur.write_wrapped(&format!("- {s}"), 9.5, 14.0, 92, 4.5);
                        }
                    }
                }
                cur.y_mm -= 1.5;
            }
        }
    }

    // Education
    if let Some(edu) = data.get("education").and_then(|v| v.as_array()) {
        if !edu.is_empty() {
            cur.section_title("Education");
            for item in edu {
                let degree = item.get("degree").and_then(|v| v.as_str()).unwrap_or("");
                let school = item
                    .get("institution")
                    .or_else(|| item.get("school"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let dates = item
                    .get("dates")
                    .or_else(|| item.get("year"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                cur.write_line(&format!("{degree} - {school}"), 10.0, &font_bold, 12.0, 4.8);
                if !dates.is_empty() {
                    cur.write_line(dates, 9.0, &font_italic, 12.0, 4.5);
                }
            }
        }
    }

    // Skills
    if let Some(skills) = data.get("skills") {
        cur.section_title("Skills");
        if let Some(arr) = skills.as_array() {
            let joined: Vec<&str> = arr.iter().filter_map(|v| v.as_str()).collect();
            cur.write_wrapped(&joined.join(", "), 9.5, 12.0, 95, 4.5);
        } else if let Some(obj) = skills.as_object() {
            for (k, v) in obj {
                let line = if let Some(arr) = v.as_array() {
                    let vals: Vec<&str> = arr.iter().filter_map(|x| x.as_str()).collect();
                    format!("{k}: {}", vals.join(", "))
                } else {
                    format!("{k}: {}", v.as_str().unwrap_or(""))
                };
                cur.write_wrapped(&line, 9.5, 12.0, 95, 4.5);
            }
        }
    }

    let out_file = File::create(output_path)?;
    cur.doc.save(&mut BufWriter::new(out_file))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_generate_pdf_unicode() {
        let dir = tempfile::tempdir().unwrap();
        let pdf_path = dir.path().join("cv_unicode.pdf");
        let resume = json!({
            "contact": {
                "name": "Ervin Popescu — Senior Architect",
                "email": "ervin@example.com",
                "location": "Bucharest, Romania"
            },
            "summary": "Cloud & Rust engineer \u{2022} builds resilient systems \u{201c}end-to-end\u{201d}.",
            "experience": [{
                "role": "Staff Engineer",
                "company": "Acme",
                "dates": "2022 \u{2013} Present",
                "details": ["Led Rust migration", "Cut p99 latency by 60%"]
            }],
            "skills": ["Rust", "Python", "Kubernetes"]
        });
        generate_resume_pdf(&resume, &pdf_path).unwrap();
        let bytes = fs::read(&pdf_path).unwrap();
        assert!(bytes.starts_with(b"%PDF-"));
        assert!(bytes.len() > 500);
    }
}
