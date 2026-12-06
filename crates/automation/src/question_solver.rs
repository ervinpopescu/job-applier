use job_applier_resume::gemini::GeminiClient;
use serde_json::Value;

/// Solves application screening questions via deterministic heuristics first,
/// falling back to Gemini when configured.
pub async fn solve_question(question: &str, profile: &Value) -> Option<String> {
    let q = question.to_lowercase();

    if q.contains("first name") {
        return profile
            .get("first_name")
            .and_then(|v| v.as_str())
            .map(String::from);
    }
    if q.contains("last name") {
        return profile
            .get("last_name")
            .and_then(|v| v.as_str())
            .map(String::from);
    }
    if q.contains("email") {
        return profile
            .get("email")
            .and_then(|v| v.as_str())
            .map(String::from);
    }
    if q.contains("phone") || q.contains("mobile") {
        return profile
            .get("phone")
            .and_then(|v| v.as_str())
            .map(String::from);
    }
    if q.contains("linkedin") {
        return profile
            .get("linkedin")
            .and_then(|v| v.as_str())
            .map(String::from);
    }
    if q.contains("github") || q.contains("portfolio") {
        return profile
            .get("github")
            .and_then(|v| v.as_str())
            .map(String::from);
    }
    if q.contains("location") || q.contains("city") {
        return profile
            .get("location")
            .and_then(|v| v.as_str())
            .map(String::from);
    }
    if q.contains("sponsorship") || q.contains("visa") {
        return profile
            .get("requires_sponsorship")
            .and_then(|v| v.as_str())
            .map(String::from)
            .or_else(|| Some("No".to_string()));
    }
    if q.contains("authorized to work") || q.contains("work authorization") {
        return Some("Yes".to_string());
    }

    if let Some(client) = GeminiClient::from_env() {
        let prompt = format!(
            "Answer this job application screening question concisely (1-2 sentences max) using only the candidate profile.\n\
             Question: {question}\nProfile: {}",
            profile
        );
        if let Ok(ans) = client.generate_text(&prompt, false).await {
            let trimmed = ans.trim().to_string();
            if !trimmed.is_empty() {
                return Some(trimmed);
            }
        }
    }

    None
}
