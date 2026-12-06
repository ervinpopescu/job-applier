use serde_json::Value;

pub fn generate_autofill_bookmarklet(profile: &Value, cover_letter: &str, cv_path: &str) -> String {
    let values = [
        (
            "firstName",
            profile
                .get("first_name")
                .and_then(Value::as_str)
                .unwrap_or(""),
        ),
        (
            "lastName",
            profile
                .get("last_name")
                .and_then(Value::as_str)
                .unwrap_or(""),
        ),
        (
            "fullName",
            profile
                .get("full_name")
                .and_then(Value::as_str)
                .unwrap_or(""),
        ),
        (
            "email",
            profile.get("email").and_then(Value::as_str).unwrap_or(""),
        ),
        (
            "phone",
            profile.get("phone").and_then(Value::as_str).unwrap_or(""),
        ),
        (
            "city",
            profile.get("city").and_then(Value::as_str).unwrap_or(""),
        ),
        (
            "country",
            profile.get("country").and_then(Value::as_str).unwrap_or(""),
        ),
        (
            "address",
            profile.get("address").and_then(Value::as_str).unwrap_or(""),
        ),
        (
            "postalCode",
            profile
                .get("postal_code")
                .and_then(Value::as_str)
                .unwrap_or(""),
        ),
        (
            "linkedin",
            profile
                .get("linkedin_url")
                .and_then(Value::as_str)
                .unwrap_or(""),
        ),
        (
            "github",
            profile
                .get("github_url")
                .and_then(Value::as_str)
                .unwrap_or(""),
        ),
        (
            "portfolio",
            profile
                .get("portfolio_url")
                .and_then(Value::as_str)
                .unwrap_or(""),
        ),
        ("coverLetter", cover_letter),
        (
            "currentCompany",
            profile
                .get("current_company")
                .and_then(Value::as_str)
                .unwrap_or(""),
        ),
        (
            "currentTitle",
            profile
                .get("current_title")
                .and_then(Value::as_str)
                .unwrap_or(""),
        ),
        ("cvPath", cv_path),
    ];
    let data = values
        .iter()
        .map(|(key, value)| format!("\"{key}\": {}", python_json_string(value)))
        .collect::<Vec<_>>()
        .join(", ");
    let source = include_str!("autofill_bookmarklet.js")
        .replace("__JOB_APPLIER_PROFILE_JSON__", &format!("{{{data}}}"));
    let minified = source
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("//"))
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        "javascript:{}{}",
        minified,
        if minified.ends_with(';') { "" } else { ";" }
    )
}

fn python_json_string(value: &str) -> String {
    let encoded = serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_string());
    let mut escaped = String::new();
    for ch in encoded.chars() {
        if ch as u32 > 0x7f {
            let mut utf16 = [0; 2];
            for unit in ch.encode_utf16(&mut utf16) {
                escaped.push_str(&format!("\\u{unit:04x}"));
            }
        } else {
            escaped.push(ch);
        }
    }
    escaped
}

/// Generates a 1-click browser autofill JavaScript snippet for a candidate profile and cover letter.
pub fn generate_autofill_script(profile: &Value, cover_letter: &str) -> String {
    let payload = serde_json::json!({
        "first_name": profile.get("first_name").and_then(|v| v.as_str()).unwrap_or(""),
        "last_name": profile.get("last_name").and_then(|v| v.as_str()).unwrap_or(""),
        "email": profile.get("email").and_then(|v| v.as_str()).unwrap_or(""),
        "phone": profile.get("phone").and_then(|v| v.as_str()).unwrap_or(""),
        "linkedin": profile.get("linkedin").and_then(|v| v.as_str()).unwrap_or(""),
        "github": profile.get("github").and_then(|v| v.as_str()).unwrap_or(""),
        "location": profile.get("location").and_then(|v| v.as_str()).unwrap_or(""),
        "cover_letter": cover_letter,
    });
    let json_str = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string());
    format!(
        r#"(function(){{
  const d = {json_str};
  const setVal = (el, val) => {{
    if (!el || !val) return;
    el.focus();
    el.value = val;
    el.dispatchEvent(new Event('input', {{ bubbles: true }}));
    el.dispatchEvent(new Event('change', {{ bubbles: true }}));
  }};
  document.querySelectorAll('input, textarea').forEach(el => {{
    const key = ((el.name || '') + ' ' + (el.id || '') + ' ' + (el.placeholder || '')).toLowerCase();
    if (key.includes('first')) setVal(el, d.first_name);
    else if (key.includes('last')) setVal(el, d.last_name);
    else if (key.includes('email')) setVal(el, d.email);
    else if (key.includes('phone') || key.includes('tel')) setVal(el, d.phone);
    else if (key.includes('linkedin')) setVal(el, d.linkedin);
    else if (key.includes('github')) setVal(el, d.github);
    else if (key.includes('location') || key.includes('city')) setVal(el, d.location);
    else if (el.tagName === 'TEXTAREA' && (key.includes('cover') || key.includes('letter'))) setVal(el, d.cover_letter);
  }});
}})();"#
    )
}

#[cfg(test)]
mod tests {
    use super::generate_autofill_bookmarklet;
    use serde_json::json;

    #[test]
    fn bookmarklet_uses_python_json_order_and_minified_source() {
        let bookmarklet = generate_autofill_bookmarklet(
            &json!({"first_name": "Ada", "full_name": "Ada Lovelace"}),
            "Letter",
            "/resume.pdf",
        );
        assert!(bookmarklet.starts_with("javascript:(function() { const data = {\"firstName\": \"Ada\", \"lastName\": \"\", \"fullName\": \"Ada Lovelace\""));
        assert!(bookmarklet.ends_with("})();"));
        assert!(!bookmarklet.contains('\n'));
        assert!(!bookmarklet.contains("// React"));
    }
}
