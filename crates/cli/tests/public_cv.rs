use printpdf::lopdf::Document;
use serde_json::{json, Value};
use std::fs;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Output};

const FIXTURE: &str = include_str!("fixtures/public-cv.json");

fn cli(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_job-applier"));
    command
        .current_dir(root)
        .env("JOB_APPLIER_ROOT", root)
        .env("JOB_APPLIER_DB_PATH", root.join("jobs.db"))
        .env("JOB_APPLIER_TRACKER_PATH", root.join("tracker.json"))
        .env("JOB_APPLIER_PROFILE_DIR", root.join("profile"))
        .env("RUST_LOG", "trace");
    command
}

fn render(root: &Path, output_dir: &str) -> Output {
    cli(root)
        .args([
            "public-cv",
            "--input",
            "master_resume.json",
            "--output-dir",
            output_dir,
        ])
        .output()
        .unwrap()
}

fn outputs(dir: &Path) -> (String, String, Vec<String>) {
    let html = fs::read_to_string(dir.join("index.html")).unwrap();
    let pdf = Document::load(dir.join("cv.pdf")).unwrap();
    let pages: Vec<_> = pdf.get_pages().into_keys().collect();
    let pdf_text = pdf.extract_text(&pages).unwrap();
    let mut links = Vec::new();
    for page in pdf.get_pages().into_values() {
        for annotation in pdf.get_page_annotations(page) {
            let action = annotation.get(b"A").unwrap().as_dict().unwrap();
            assert_eq!(action.get(b"S").unwrap().as_name().unwrap(), b"URI");
            links.push(
                String::from_utf8(action.get(b"URI").unwrap().as_str().unwrap().to_vec()).unwrap(),
            );
        }
    }
    (html, pdf_text, links)
}

#[test]
fn renders_matching_public_content_without_touching_input_or_private_data() {
    let root = tempfile::tempdir().unwrap();
    let input = root.path().join("master_resume.json");
    fs::write(&input, FIXTURE).unwrap();
    let result = render(root.path(), "public");
    assert!(result.status.success(), "{result:?}");
    let (html, pdf, links) = outputs(&root.path().join("public"));
    let logs = String::from_utf8([result.stdout, result.stderr].concat()).unwrap();
    for text in [
        "Example City, Example Country",
        "Builds public software",
        "Engineer at Example Works",
        "2022 - Present",
        "Built a synthetic service.",
        "Synthetic Project",
        "A public project detail.",
        "Example Degree - Example College",
        "Completed coursework.",
        "Rust, SQL",
    ] {
        assert!(html.contains(text), "HTML missing {text}");
        assert!(pdf.contains(text), "PDF missing {text}");
    }
    assert!(html.contains("Robin &amp; North"));
    assert!(pdf.contains("Robin & North"));
    assert!(html.contains("Result&lt;T, E&gt; with &gt;10 years of work and &lt;20ms latency."));
    assert!(html.contains("&lt;b&gt;Literal markup&lt;/b&gt;"));
    assert!(!html.contains("<b>Literal markup</b>"));
    assert!(pdf.contains("Result<T, E> with >10 years of work and <20ms latency."));
    assert!(pdf.contains("<b>Literal markup</b>"));
    assert!(html.contains("name=\"viewport\""));
    assert!(html.contains("@media print"));
    for url in [
        "https://github.com/example-robin",
        "https://www.linkedin.com/in/example-robin",
        "https://cv.example.org/robin",
    ] {
        assert!(html.contains(&format!("href=\"{url}\"")));
        assert!(pdf.contains(url));
        assert!(links.iter().any(|link| link == url));
    }
    for output in [&html, &pdf, &links.join("\n"), &logs] {
        for private in [
            "PRIVATE_",
            "private-mail@example.org",
            "+1 555 0100",
            "<script>",
        ] {
            assert!(!output.contains(private), "leaked {private}");
        }
    }
    assert_eq!(fs::read_to_string(&input).unwrap(), FIXTURE);
    assert!(!render(root.path(), "master_resume.json").status.success());
    #[cfg(unix)]
    {
        let dir = root.path().join("public");
        fs::write(dir.join("index.html"), "Previous output").unwrap();
        fs::remove_file(dir.join("cv.pdf")).unwrap();
        std::os::unix::fs::symlink(&input, dir.join("cv.pdf")).unwrap();
        let result = render(root.path(), "public");
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains("resolves to the master resume"));
        assert_eq!(
            fs::read_to_string(dir.join("index.html")).unwrap(),
            "Previous output"
        );
        assert!(fs::symlink_metadata(dir.join("cv.pdf"))
            .unwrap()
            .is_symlink());
    }
    assert_eq!(fs::read_to_string(&input).unwrap(), FIXTURE);
    assert!(!root.path().join("jobs.db").exists());
    assert!(!root.path().join("profile").exists());
    assert!(!root.path().join("tracker.json").exists());
}

#[test]
fn replaces_existing_outputs_without_changing_open_files() {
    let root = tempfile::tempdir().unwrap();
    let input = root.path().join("master_resume.json");
    fs::write(&input, FIXTURE).unwrap();
    let dir = root.path().join("public");
    assert!(render(root.path(), "public").status.success());

    let paths = [dir.join("index.html"), dir.join("cv.pdf")];
    let original = paths.each_ref().map(|path| fs::read(path).unwrap());
    let readers = paths.each_ref().map(|path| fs::File::open(path).unwrap());
    fs::write(dir.join("keep.txt"), "Unrelated file").unwrap();
    let updated = FIXTURE.replace("Builds public software", "Updates public software");
    fs::write(&input, &updated).unwrap();
    let result = render(root.path(), "public");
    assert!(result.status.success(), "{result:?}");

    for (mut reader, expected) in readers.into_iter().zip(original) {
        let mut contents = Vec::new();
        reader.read_to_end(&mut contents).unwrap();
        assert_eq!(contents, expected);
    }
    let (html, pdf, _) = outputs(&dir);
    assert!(html.contains("Updates public software"));
    assert!(pdf.contains("Updates public software"));
    assert_eq!(fs::read_to_string(input).unwrap(), updated);
    assert_eq!(
        fs::read_to_string(dir.join("keep.txt")).unwrap(),
        "Unrelated file"
    );
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 3);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for path in paths {
            assert_eq!(
                fs::metadata(path).unwrap().permissions().mode() & 0o7777,
                0o644
            );
        }
    }
}

#[test]
fn fits_prose_on_pdf_lines_without_overflowing_wide_words() {
    let root = tempfile::tempdir().unwrap();
    let prose = "Builds resilient services and keeps delivery simple with small, tested changes every week.";
    let accented = "écho ".repeat(17).trim_end().to_owned();
    let wide = "W".repeat(60);
    let fixture = json!({"summary": format!("{prose}\n{accented}\n{wide}")});
    fs::write(root.path().join("master_resume.json"), fixture.to_string()).unwrap();
    assert!(render(root.path(), "public").status.success());
    let (_, pdf, _) = outputs(&root.path().join("public"));
    assert!(pdf.lines().any(|line| line == prose), "{pdf}");
    // lopdf 0.31 can decode the accent with StandardEncoding instead of WinAnsi.
    assert!(
        pdf.lines().any(|line| line.matches("cho").count() == 17),
        "{pdf}"
    );
    let wide_lines: Vec<_> = pdf.lines().filter(|line| line.starts_with('W')).collect();
    assert_eq!(wide_lines.concat(), wide);
    assert!(wide_lines.iter().all(|line| line.len() <= 55));
}

#[test]
fn omits_unsafe_links_and_address_like_location_and_keeps_parse_errors_generic() {
    let root = tempfile::tempdir().unwrap();
    let input = root.path().join("master_resume.json");
    let mut fixture: Value = serde_json::from_str(FIXTURE).unwrap();
    fixture["contact"]["location"] = json!("Example Town, Example Country");
    fs::write(&input, fixture.to_string()).unwrap();
    assert!(render(root.path(), "legacy-location").status.success());
    let (html, pdf, _) = outputs(&root.path().join("legacy-location"));
    assert!(html.contains("Example Town, Example Country"));
    assert!(pdf.contains("Example Town, Example Country"));

    fixture["contact"]["location"] = json!("123 PRIVATE_STREET, Example City, Example Country");
    for (index, links) in [
        [
            "java\tscript:PRIVATE_JS",
            "data:text/html,PRIVATE_DATA",
            "file:///PRIVATE_FILE",
        ],
        [
            "https://github.com@outside.example/PRIVATE_CREDENTIAL",
            "//linkedin.com/PRIVATE_RELATIVE",
            "mailto:PRIVATE_MAIL",
        ],
        [
            "https://github.com.outside.example/PRIVATE_IMPOSTOR",
            "https://www.linkedin.com/\"><img",
            "https://user:PRIVATE_PASSWORD@cv.example.org",
        ],
        ["", "", "https://localhost/PRIVATE_HOST"],
        ["", "", "https://dev.localhost./PRIVATE_HOST"],
        ["", "", "https://127.0.0.1/PRIVATE_HOST"],
        ["", "", "https://10.0.0.1/PRIVATE_HOST"],
        ["", "", "https://[::1]/PRIVATE_HOST"],
        ["", "", "https://[fd00::1]/PRIVATE_HOST"],
        ["", "", "https://[::ffff:127.0.0.1]/PRIVATE_HOST"],
    ]
    .into_iter()
    .enumerate()
    {
        for (field, link) in ["github", "linkedin", "website"].into_iter().zip(links) {
            fixture["contact"][field] = json!(link);
        }
        fs::write(&input, fixture.to_string()).unwrap();
        let dir = format!("rejected-{index}");
        assert!(render(root.path(), &dir).status.success());
        let (html, pdf, links) = outputs(&root.path().join(dir));
        assert!(links.is_empty(), "published from input links {links:?}");
        for output in [html, pdf] {
            assert!(!output.contains("PRIVATE_"));
            assert!(!output.contains("Example City"));
        }
    }

    fs::write(&input, r#"{"notes":"PRIVATE_PARSE", "other": broken}"#).unwrap();
    let result = render(root.path(), "bad-input");
    assert!(!result.status.success());
    let stderr = String::from_utf8(result.stderr).unwrap();
    assert!(stderr.contains("master resume must be a readable JSON object"));
    assert!(!stderr.contains("PRIVATE_PARSE"));
    assert!(!root.path().join("bad-input").exists());
    assert!(!cli(root.path())
        .args(["public-cv", "--output-dir", "missing-input"])
        .output()
        .unwrap()
        .status
        .success());
}
