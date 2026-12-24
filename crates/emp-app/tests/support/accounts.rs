use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::json;
use std::time::{SystemTime, UNIX_EPOCH};

use super::Emp;

pub fn import_account(emp: &Emp, id: &str, token: &str, owner: &str) {
    let response = emp.post(
        "/api/accounts/import",
        &json!({"id": id, "name": id, "prefix": id,
            "auth_json": {"tokens": {"access_token": token,
                "refresh_token": "fixture-refresh", "account_id": owner}}}),
    );
    assert_eq!(response.status, 200, "{}", response.text());
}

pub fn subscription_token(owner: &str, plan: &str) -> String {
    let expiry = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_secs()
        + 86400;
    let claims = json!({"exp":expiry,"https://api.openai.com/auth":{
        "chatgpt_account_id":owner,"chatgpt_plan_type":plan}});
    format!("e30.{}.fixture", URL_SAFE_NO_PAD.encode(claims.to_string()))
}
