use serde_json::{Value, json};

fn status_text(status: &str) -> &str {
    match status {
        "enabled" => "登録済み / Configured",
        "disabled" => "未登録 / Not configured",
        "conflict" => "同名設定あり / Name conflict",
        "error" => "エラー / Error",
        "not-detected" => "未検出 / Not detected",
        other => other,
    }
}

pub(super) fn project(input: &Value) -> Option<Value> {
    let clients = super::object(input, "clients")?;
    let rows = clients["rows"].as_array()?;
    let mut detected = 0;
    let mut configured = 0;
    let mut problems = Vec::new();
    let rows = rows.iter().map(|row| {
        let name = row["name"].as_str().unwrap_or("undefined");
        let status = row["status"].as_str().unwrap_or("undefined");
        let message = row["message"].as_str();
        detected += usize::from(super::is_true(row, "detected"));
        configured += usize::from(status == "enabled");
        if matches!(status, "error" | "conflict") {
            problems.push(format!("{name}: {}", message.unwrap_or("undefined")));
        }
        json!({ "name": name, "statusText": status_text(status), "message": message.unwrap_or("") })
    }).collect::<Vec<_>>();
    let problem = match clients["error"].as_str() {
        Some(error) if !error.is_empty() => error.to_owned(),
        _ => problems.join("\n"),
    };
    let busy = super::is_true(clients, "busy");
    let (status, configured) = if busy {
        (
            vec!["AI クライアントを更新しています… / Updating AI clients…".to_owned()],
            None,
        )
    } else {
        let configured = format!("{configured} 件に登録済み / {configured} configured");
        (
            vec![
                format!("{detected} 件を検出 / {detected} detected"),
                configured.clone(),
            ],
            Some(configured),
        )
    };
    Some(
        json!({ "rows": rows, "problem": problem, "busy": busy, "status": status, "configured": configured }),
    )
}

#[cfg(test)]
mod tests;
