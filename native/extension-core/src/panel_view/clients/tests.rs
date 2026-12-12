use super::*;

#[test]
fn aggregates_rows_counts_status_and_client_problems() {
    let view = project(&json!({
        "clients": {
            "busy":false,
            "rows":[
                {"name":"Claude","detected":true,"status":"enabled"},
                {"name":"Codex","detected":true,"status":"conflict","message":"exists"},
                {"name":"Cursor","detected":false,"status":"not-detected"}
            ]
        }
    }))
    .unwrap();
    assert_eq!(
        view["status"],
        json!(["2 件を検出 / 2 detected", "1 件に登録済み / 1 configured"])
    );
    assert_eq!(view["configured"], "1 件に登録済み / 1 configured");
    assert_eq!(view["problem"], "Codex: exists");
    assert_eq!(
        view["rows"][1],
        json!({"name":"Codex","statusText":"同名設定あり / Name conflict","message":"exists"})
    );
}

#[test]
fn busy_retains_row_status_and_defers_the_configured_count() {
    let view = project(&json!({
        "clients": {
            "busy":true, "error":"overall problem",
            "rows":[{"name":"Codex","detected":true,"status":"error","message":"row problem"}]
        }
    }))
    .unwrap();
    assert_eq!(view["busy"], true);
    assert_eq!(view["configured"], Value::Null);
    assert_eq!(view["problem"], "overall problem");
    assert_eq!(
        view["status"],
        json!(["AI クライアントを更新しています… / Updating AI clients…"])
    );
    assert_eq!(view["rows"][0]["statusText"], "エラー / Error");
}
