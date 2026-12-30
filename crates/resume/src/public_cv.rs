use crate::pdf::render_public_pdf;
use anyhow::{bail, Context, Result};
use job_applier_core::egress::is_blocked_ip;
use serde::Serialize;
use serde_json::Value;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{ErrorKind, Write as _};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use tempfile::NamedTempFile;
use url::{Host, Url};

pub(super) struct PublicCv<'a> {
    pub name: &'a str,
    pub location: String,
    pub links: Vec<(&'static str, Url)>,
    pub sections: Vec<(&'static str, Vec<Entry<'a>>)>,
}

#[derive(Default)]
pub(super) struct Entry<'a> {
    pub title: String,
    pub dates: &'a str,
    pub text: String,
    pub bullets: Vec<&'a str>,
}

impl Entry<'_> {
    fn has_content(&self) -> bool {
        !self.title.is_empty()
            || !self.dates.is_empty()
            || !self.text.is_empty()
            || !self.bullets.is_empty()
    }
}

fn plain(value: &Value) -> Option<&str> {
    let text = value.as_str()?.trim();
    (!text.is_empty()
        && !text
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t')))
    .then_some(text)
}

fn field<'a>(item: &'a Value, keys: &[&str]) -> &'a str {
    keys.iter().find_map(|key| plain(&item[key])).unwrap_or("")
}

fn list(value: &Value) -> Vec<&str> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(plain)
        .collect()
}

fn joined(first: &str, second: &str, separator: &str) -> String {
    [first, second]
        .into_iter()
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join(separator)
}

fn public_location(contact: &Value) -> String {
    let location = &contact["location"];
    let pair = location["city"]
        .as_str()
        .zip(location["country"].as_str())
        .or_else(|| contact["city"].as_str().zip(contact["country"].as_str()))
        .or_else(|| location.as_str()?.split_once(','));
    pair.map(|(city, country)| (city.trim(), country.trim()))
        .filter(|(city, country)| {
            [*city, *country].into_iter().all(|part| {
                part.chars().any(char::is_alphabetic)
                    && part
                        .chars()
                        .all(|c| c.is_alphabetic() || " .-'’".contains(c))
            })
        })
        .map_or_else(String::new, |(city, country)| format!("{city}, {country}"))
}

fn public_link(value: &Value, domain: Option<&str>) -> Option<Url> {
    let text = plain(value)?;
    let (_, authority_and_path) = text.split_once("://")?;
    if text.contains(['\\', '"', '\'', '@', '<', '>'])
        || text.chars().any(char::is_whitespace)
        || authority_and_path.starts_with(['/', '?', '#'])
    {
        return None;
    }
    let mut url = Url::parse(text).ok()?;
    let host = url.host_str()?;
    if !matches!(url.scheme(), "http" | "https")
        || domain.is_some_and(|domain| host.strip_prefix("www.").unwrap_or(host) != domain)
    {
        return None;
    }
    let blocked_host = match url.host()? {
        Host::Domain(host) => {
            let host = host.trim_end_matches('.');
            host == "localhost" || host.ends_with(".localhost") || host == "localhost.localdomain"
        }
        Host::Ipv4(ip) => is_blocked_ip(ip.into()),
        Host::Ipv6(ip) => is_blocked_ip(ip.into()),
    };
    if blocked_host {
        return None;
    }
    url.set_query(None);
    url.set_fragment(None);
    Some(url)
}

impl<'a> PublicCv<'a> {
    fn project(data: &'a Value) -> Self {
        let contact = &data["contact"];
        let mut cv = Self {
            name: plain(&contact["name"]).unwrap_or("Curriculum vitae"),
            location: public_location(contact),
            links: [
                ("GitHub", "github", Some("github.com")),
                ("LinkedIn", "linkedin", Some("linkedin.com")),
                ("Website", "website", None),
            ]
            .into_iter()
            .filter_map(|(label, field, domain)| {
                public_link(&contact[field], domain).map(|url| (label, url))
            })
            .collect(),
            sections: Vec::new(),
        };

        cv.section(
            "Professional summary",
            [Entry {
                text: field(data, &["summary"]).into(),
                ..Entry::default()
            }],
        );
        cv.section(
            "Experience",
            data["experience"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|item| Entry {
                    title: joined(
                        field(item, &["role", "title"]),
                        field(item, &["company"]),
                        " at ",
                    ),
                    dates: field(item, &["dates", "period"]),
                    bullets: list(if item["details"].is_array() {
                        &item["details"]
                    } else {
                        &item["bullets"]
                    }),
                    ..Entry::default()
                }),
        );
        cv.section(
            "Projects",
            data["projects"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|item| Entry {
                    title: field(item, &["name", "title"]).into(),
                    text: field(item, &["description"]).into(),
                    bullets: list(&item["details"]),
                    ..Entry::default()
                }),
        );
        let education = &data["education"];
        let schools = education
            .as_array()
            .map_or_else(|| std::slice::from_ref(education), Vec::as_slice);
        cv.section(
            "Education",
            schools.iter().map(|item| Entry {
                title: joined(
                    field(item, &["degree"]),
                    field(item, &["institution", "school"]),
                    " - ",
                ),
                dates: field(item, &["dates", "year"]),
                text: field(item, &["details"]).into(),
                ..Entry::default()
            }),
        );
        cv.section(
            "Skills",
            [Entry {
                text: list(&data["skills"]).join(", "),
                ..Entry::default()
            }],
        );
        cv
    }

    fn section(&mut self, title: &'static str, entries: impl IntoIterator<Item = Entry<'a>>) {
        let entries: Vec<_> = entries.into_iter().filter(Entry::has_content).collect();
        if !entries.is_empty() {
            self.sections.push((title, entries));
        }
    }

    fn html(&self) -> String {
        let mut html = include_str!("public_cv.html").replace("{name}", &escape(self.name));
        if !self.location.is_empty() {
            writeln!(html, "<p>{}</p>", escape(&self.location)).unwrap();
        }
        if !self.links.is_empty() {
            html.push_str("<ul class=\"links\">\n");
            for (label, url) in &self.links {
                let url = escape(url.as_str());
                writeln!(html, "<li>{label} <a href=\"{url}\">{url}</a></li>").unwrap();
            }
            html.push_str("</ul>\n");
        }
        html.push_str("</header>\n");
        for (title, entries) in &self.sections {
            writeln!(html, "<section><h2>{title}</h2>").unwrap();
            for entry in entries {
                html.push_str("<div class=\"entry\">\n");
                if !entry.title.is_empty() {
                    writeln!(html, "<h3>{}</h3>", escape(&entry.title)).unwrap();
                }
                if !entry.dates.is_empty() {
                    writeln!(html, "<p class=\"dates\">{}</p>", escape(entry.dates)).unwrap();
                }
                if !entry.text.is_empty() {
                    writeln!(html, "<p>{}</p>", escape(&entry.text)).unwrap();
                }
                if !entry.bullets.is_empty() {
                    html.push_str("<ul>\n");
                    for bullet in &entry.bullets {
                        writeln!(html, "<li>{}</li>", escape(bullet)).unwrap();
                    }
                    html.push_str("</ul>\n");
                }
                html.push_str("</div>\n");
            }
            html.push_str("</section>\n");
        }
        html.push_str("</main>\n</body>\n</html>\n");
        html
    }
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

#[derive(Debug, Clone, Serialize)]
pub struct PublicCvLink {
    pub label: String,
    pub url: String,
}

pub const EXCLUDED_CONTACT_FIELDS: [&str; 4] = ["email", "phone", "address", "postal_code"];

#[derive(Debug, Clone, Serialize)]
pub struct PublicCvPreview {
    pub name: String,
    pub location: String,
    pub links: Vec<PublicCvLink>,
    pub section_titles: Vec<String>,
    pub section_count: usize,
    pub html: String,
    pub stripped_pii_fields: Vec<&'static str>,
    pub excluded_contact_fields: Vec<&'static str>,
}

/// Projects master resume JSON through the public CV field allowlist.
pub fn preview_public_cv(data: &Value) -> PublicCvPreview {
    let cv = PublicCv::project(data);
    let contact = data.get("contact").and_then(Value::as_object);
    let stripped_pii_fields = EXCLUDED_CONTACT_FIELDS
        .into_iter()
        .filter(|field| {
            contact
                .and_then(|c| c.get(*field))
                .is_some_and(|v| match v {
                    Value::String(s) => !s.trim().is_empty(),
                    Value::Null => false,
                    _ => true,
                })
        })
        .collect();
    PublicCvPreview {
        name: cv.name.to_string(),
        location: cv.location.clone(),
        links: cv
            .links
            .iter()
            .map(|(label, url)| PublicCvLink {
                label: (*label).to_string(),
                url: url.to_string(),
            })
            .collect(),
        section_titles: cv
            .sections
            .iter()
            .map(|(title, _)| (*title).to_string())
            .collect(),
        section_count: cv.sections.len(),
        html: cv.html(),
        stripped_pii_fields,
        excluded_contact_fields: EXCLUDED_CONTACT_FIELDS.to_vec(),
    }
}

/// Render a public CV and atomically replace each published file.
pub fn render_public_cv(input: &Path, output_dir: &Path) -> Result<()> {
    let input_path = fs::canonicalize(input).context("could not resolve master resume")?;
    let input = File::open(&input_path).context("could not open master resume")?;
    // A parse error can quote input, including a private key or value.
    let data: Value = serde_json::from_reader(input)
        .ok()
        .filter(Value::is_object)
        .context("master resume must be a readable JSON object")?;
    let cv = PublicCv::project(&data);
    let html = cv.html();
    let pdf = render_public_pdf(&cv).context("could not render public CV PDF")?;

    fs::create_dir_all(output_dir).context("could not prepare public CV output directory")?;
    // Stage both files before replacing either published path.
    let mut staged = Vec::new();
    for (name, bytes) in [("index.html", html.as_bytes()), ("cv.pdf", pdf.as_slice())] {
        let path = output_dir.join(name);
        match fs::canonicalize(&path) {
            Ok(existing) if existing == input_path => {
                bail!("public CV {name} resolves to the master resume")
            }
            Ok(existing) if existing.is_dir() => bail!("public CV {name} resolves to a directory"),
            Ok(_) => (),
            Err(err) if err.kind() == ErrorKind::NotFound => (),
            Err(err) => {
                return Err(err).with_context(|| format!("could not resolve public CV {name}"))
            }
        }
        let temp = stage_output(output_dir, bytes)
            .with_context(|| format!("could not stage public CV {name}"))?;
        staged.push((name, path, temp));
    }
    for (name, path, temp) in staged {
        temp.persist(path)
            .map_err(|err| err.error)
            .with_context(|| format!("could not publish public CV {name}"))?;
    }
    Ok(())
}

fn stage_output(dir: &Path, bytes: &[u8]) -> std::io::Result<NamedTempFile> {
    let mut temp = NamedTempFile::new_in(dir)?;
    temp.write_all(bytes)?;
    #[cfg(unix)]
    temp.as_file()
        .set_permissions(fs::Permissions::from_mode(0o644))?;
    temp.as_file().sync_all()?;
    Ok(temp)
}

#[cfg(test)]
mod preview_tests {
    use super::preview_public_cv;
    use serde_json::json;

    #[test]
    fn preview_public_cv_excludes_pii_and_keeps_allowlisted_fields() {
        let data = json!({
            "contact": {
                "name": "Ada Lovelace",
                "email": "ada.private@example.test",
                "phone": "+40-700-555-1234",
                "address": "123 Secret Lane",
                "postal_code": "010101",
                "city": "London",
                "country": "UK",
                "github": "https://github.com/adalovelace",
                "linkedin": "https://www.linkedin.com/in/adalovelace"
            },
            "summary": "Systems engineer.",
            "skills": ["Rust", "Angular"]
        });
        let preview = preview_public_cv(&data);
        assert_eq!(preview.name, "Ada Lovelace");
        assert_eq!(preview.location, "London, UK");
        assert_eq!(preview.links.len(), 2);
        assert_eq!(preview.section_count, 2);
        assert!(!preview.html.contains("ada.private@example.test"));
        assert!(!preview.html.contains("+40-700-555-1234"));
        assert!(!preview.html.contains("123 Secret Lane"));
        assert!(!preview.html.contains("010101"));
        assert_eq!(
            preview.excluded_contact_fields,
            vec!["email", "phone", "address", "postal_code"]
        );
        assert_eq!(
            preview.stripped_pii_fields,
            vec!["email", "phone", "address", "postal_code"]
        );

        let minimal = preview_public_cv(&json!({
            "contact": { "name": "Ada Lovelace" },
            "summary": "Systems engineer."
        }));
        assert_eq!(
            minimal.excluded_contact_fields,
            vec!["email", "phone", "address", "postal_code"]
        );
        assert!(minimal.stripped_pii_fields.is_empty());
    }
}
