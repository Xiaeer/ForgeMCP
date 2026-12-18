use super::*;

async fn allow(app: &App, nonce: &str, fields: &str) -> Response {
    let data = format!("nonce={nonce}&decision=allow&{fields}");
    post(app, "/authorize", &data, false).await
}

async fn rejected(response: Response, status: u16) -> String {
    assert_eq!(response.status(), status);
    assert!(!response.headers().contains_key(header::LOCATION));
    assert!(!response.headers().contains_key(header::SET_COOKIE));
    assert!(
        response.headers()[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("text/html")
    );
    body(response).await
}

#[tokio::test]
async fn pairing_page_validates_the_complete_code_and_uses_the_primary_submit_action() {
    let app = fixture();
    let page = body(call(&app, Method::GET, &auth_uri(&app), "", &[]).await).await;
    assert!(page.contains(r#"pattern="[0-9a-f]{32}""#));
    assert!(page.contains("required") && !page.contains("maxlength="));
    let first_button = page.split_once("<button ").unwrap().1;
    assert!(first_button.starts_with(r#"type="submit" name="decision" value="allow""#));
    assert!(page.contains(r#"value="deny" formnovalidate>取消"#));
}

#[tokio::test]
async fn correcting_a_typo_preserves_the_original_deadline_and_callback() {
    let app = fixture();
    let first = nonce(&app).await;
    let deadline = app.store.lock().unwrap().form_deadline(&first).unwrap();
    let response = allow(&app, &first, "pairing=mistyped").await;
    assert_eq!(response.headers()[header::REFERRER_POLICY], "strict-origin");
    let page = rejected(response, 403).await;
    assert!(page.contains("还可尝试 2 次") && page.contains("role=\"alert\""));
    assert!(!page.contains("mistyped") && !page.contains(&app.pairing));
    let retry = page_nonce(&page);
    assert_ne!(retry, first);
    assert_eq!(
        app.store.lock().unwrap().form_deadline(retry),
        Some(deadline)
    );
    assert_eq!(app.store.lock().unwrap().issued(), (0, 0, 0));
    let approved = allow(&app, retry, &format!("pairing={}", app.pairing)).await;
    assert_eq!(approved.status(), StatusCode::SEE_OTHER);
    let url = Url::parse(approved.headers()[header::LOCATION].to_str().unwrap()).unwrap();
    assert_eq!(url.as_str().split('?').next(), Some(CALLBACK));
    assert!(
        url.query_pairs()
            .any(|(k, v)| k == "state" && v == "state&test")
    );
}

#[tokio::test]
async fn expired_page_guides_the_user_to_start_again() {
    let app = fixture();
    let form = nonce(&app).await;
    app.store.lock().unwrap().expire_forms();
    let expired = allow(&app, &form, &format!("pairing={}", app.pairing)).await;
    let message = rejected(expired, 400).await;
    assert!(message.contains("此授权页已失效") && !message.contains("<form"));
    assert_eq!(app.store.lock().unwrap().issued(), (0, 0, 0));
    let fresh = nonce(&app).await;
    assert_ne!(fresh, form);
}

#[tokio::test]
async fn cancelling_before_entering_the_code_returns_to_the_app() {
    let app = fixture();
    let cancel = format!("nonce={}&decision=deny", nonce(&app).await);
    let denied = post(&app, "/authorize", &cancel, false).await;
    assert_eq!(denied.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        denied.headers()[header::LOCATION],
        format!("{CALLBACK}?state=state%26test&error=access_denied")
    );
    assert_eq!(app.store.lock().unwrap().issued(), (0, 0, 0));
}

#[tokio::test]
async fn busy_service_rejects_pairing_without_losing_security_headers() {
    let app = fixture();
    let form = nonce(&app).await;
    let _busy = app
        .requests
        .try_acquire_many(app.requests.available_permits() as u32)
        .unwrap();
    let response = allow(&app, &form, &format!("pairing={}", app.pairing)).await;
    assert_eq!(response.headers()[header::REFERRER_POLICY], "no-referrer");
    assert!(
        response
            .headers()
            .contains_key(header::CONTENT_SECURITY_POLICY)
    );
    let page = rejected(response, 429).await;
    assert!(page.contains("暂时无法处理授权") && !page.contains(&app.pairing));
    assert_eq!(app.store.lock().unwrap().issued(), (0, 0, 0));
}
