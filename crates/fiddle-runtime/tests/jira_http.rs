mod support;

use fiddle_runtime::jira::http::CLAMP;
use fiddle_runtime::jira::{JiraError, JiraHttp};
use fiddle_runtime::REDACTED;
use std::time::{Duration, Instant};
use support::stub_jira::{
    client_for, client_waiting, StubJira, ENCODED, ISSUE, PATIENT, TOKEN, USER,
};
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn the_request_carries_a_basic_header_and_the_client_never_prints_it() {
    let server = StubJira::start().await;
    let jira = client_for(&server);

    let answer = jira
        .api("GET", ISSUE, None, &CancellationToken::new())
        .await
        .expect("the stub answers");

    assert_eq!(answer.status, 200);
    assert_eq!(answer.body["key"], "IDENT-1");
    assert_eq!(
        server.last_authorization().await,
        format!("Basic {ENCODED}"),
        "the wire header is the pinned encoding of {USER}:{TOKEN}, read off the socket"
    );
    assert_eq!(
        server.request_lines().await,
        [format!("GET {ISSUE} HTTP/1.1")],
        "one round trip reached the site, so the header above was really sent"
    );
}

#[tokio::test]
async fn a_body_echoing_the_token_never_reaches_an_error_string() {
    let server = StubJira::start().await;
    server
        .answer_with_body(&format!("{TOKEN} is not json"))
        .await;
    let jira = client_for(&server);

    let error = jira
        .api("GET", ISSUE, None, &CancellationToken::new())
        .await
        .expect_err("a non-json body is malformed");

    let said = format!("{error}");
    assert!(
        said.contains("is not json"),
        "the answered body reached the error, so the absence below is redaction: {said}"
    );
    assert!(
        said.contains(REDACTED),
        "the token was replaced rather than dropped: {said}"
    );
    assert!(
        !said.contains(TOKEN),
        "the error must not carry the token: {said}"
    );
}

#[tokio::test]
async fn a_body_echoing_the_sent_header_never_reaches_an_error_string() {
    let server = StubJira::start().await;
    server
        .answer_with_body(&format!("Basic {ENCODED} was rejected"))
        .await;
    let jira = client_for(&server);

    let error = jira
        .api("GET", ISSUE, None, &CancellationToken::new())
        .await
        .expect_err("a non-json body is malformed");

    let said = format!("{error}");
    assert!(
        said.contains("was rejected"),
        "the answered body reached the error: {said}"
    );
    assert!(
        !said.contains(ENCODED),
        "the encoded credential must not survive as its own header value: {said}"
    );
}

#[tokio::test]
async fn an_oversized_multibyte_body_is_clamped_on_a_character_boundary() {
    let server = StubJira::start().await;
    server.answer_with_body(&"é".repeat(50_000)).await;
    let jira = client_for(&server);

    let error = jira
        .api("GET", ISSUE, None, &CancellationToken::new())
        .await
        .expect_err("a non-json body is malformed");

    let said = format!("{error}");
    assert!(
        said.len() < 4096,
        "the error must be bounded, got {} bytes",
        said.len()
    );
    assert!(
        said.contains("elided"),
        "the clamp must say it clamped: {said}"
    );
    assert!(
        said.contains('é'),
        "the clamp kept the head of the answered body: {said}"
    );
}

#[tokio::test]
async fn a_token_straddling_the_clamp_is_replaced_before_the_cut_and_not_after() {
    let planted = "s3cr3t-continues-past-the-cut";
    let server = StubJira::start().await;
    server
        .answer_with_body(&format!("{}{planted}", "x".repeat(CLAMP - 6)))
        .await;
    let jira = JiraHttp::new(server.base_url(), USER, planted, PATIENT).expect("the client builds");

    let error = jira
        .api("GET", ISSUE, None, &CancellationToken::new())
        .await
        .expect_err("a non-json body is malformed");

    let said = format!("{error}");
    assert!(
        said.contains(&"x".repeat(1_000)) && said.contains("elided"),
        "the answered body reached the error and was clamped: {} bytes",
        said.len()
    );
    assert!(
        !said.contains("s3cr3t"),
        "clamping before redacting would leave the token's first six bytes at the cut: {said}"
    );
}

#[tokio::test]
async fn an_empty_credential_half_redacts_nothing_it_was_not_given() {
    let server = StubJira::start().await;
    server.answer_with_body("plain text").await;
    let jira = JiraHttp::new(server.base_url(), USER, "", PATIENT).expect("the client builds");

    let error = jira
        .api("GET", ISSUE, None, &CancellationToken::new())
        .await
        .expect_err("a non-json body is malformed");

    let said = format!("{error}");
    assert!(
        said.contains("plain text"),
        "an empty token replaces no byte of an answer: {said}"
    );
    assert!(
        !said.contains(&format!("{REDACTED}p")),
        "an empty pattern must not be handed to replace: {said}"
    );
}

#[tokio::test]
async fn a_read_that_is_never_answered_ends_at_its_timeout() {
    let server = StubJira::start().await;
    server.stays_silent().await;
    let jira = client_waiting(&server, Duration::from_millis(300));

    let started = Instant::now();
    let error = jira
        .api("GET", ISSUE, None, &CancellationToken::new())
        .await
        .expect_err("a silent site cannot answer");
    let waited = started.elapsed();

    assert!(
        matches!(error, JiraError::Unreachable(_)),
        "a site that never answers could not be reached: {error}"
    );
    assert!(
        waited >= Duration::from_millis(300),
        "the configured timeout is what ended the call, not something faster: {waited:?}"
    );
    assert!(
        waited < Duration::from_secs(5),
        "the call is bounded and did not hang: {waited:?}"
    );
    assert_eq!(
        server.request_lines().await.len(),
        1,
        "the request did reach the site, so the timeout above is a read timeout"
    );
}

#[tokio::test]
async fn a_read_cancelled_while_it_waits_returns_before_its_timeout() {
    let server = StubJira::start().await;
    server.stays_silent().await;
    let jira = client_for(&server);
    let cancel = CancellationToken::new();

    let started = Instant::now();
    let (answered, ()) = tokio::join!(jira.api("GET", ISSUE, None, &cancel), async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        cancel.cancel();
    });
    let waited = started.elapsed();

    let error = answered.expect_err("a cancelled read is a failure");
    assert_eq!(
        format!("{error}"),
        "the site could not be reached: cancelled",
        "a cancelled read says so"
    );
    assert!(
        waited < PATIENT / 2,
        "cancellation ended the call well inside its {PATIENT:?} timeout: {waited:?}"
    );
    assert_eq!(
        server.request_lines().await.len(),
        1,
        "the call was in flight when it was cancelled"
    );
}

#[tokio::test]
async fn a_read_cancelled_before_it_starts_sends_nothing() {
    let server = StubJira::start().await;
    let jira = client_for(&server);
    let cancel = CancellationToken::new();
    cancel.cancel();

    let error = jira
        .api("GET", ISSUE, None, &cancel)
        .await
        .expect_err("a cancelled read is a failure");

    assert_eq!(
        format!("{error}"),
        "the site could not be reached, so nothing was sent: cancelled before the request was \
         sent"
    );
    assert!(
        server.request_lines().await.is_empty(),
        "a cancelled read reaches the site with nothing: {:?}",
        server.request_lines().await
    );
}

#[tokio::test]
async fn a_method_the_client_cannot_send_is_refused_before_the_site_is_reached() {
    let server = StubJira::start().await;
    let jira = client_for(&server);

    let error = jira
        .api("GET ISSUE", ISSUE, None, &CancellationToken::new())
        .await
        .expect_err("a method with a space is not a method");

    assert!(
        matches!(error, JiraError::Malformed(_)),
        "an unsendable method is malformed: {error}"
    );
    assert!(
        server.request_lines().await.is_empty(),
        "nothing was sent: {:?}",
        server.request_lines().await
    );
}

#[tokio::test]
async fn a_body_the_caller_supplies_reaches_the_site_as_json() {
    let server = StubJira::start().await;
    let jira = client_for(&server);

    let answer = jira
        .api(
            "PUT",
            ISSUE,
            Some(&serde_json::json!({"fields": {"summary": "one"}})),
            &CancellationToken::new(),
        )
        .await
        .expect("the stub answers");

    assert_eq!(answer.status, 200);
    assert_eq!(
        server.request_lines().await,
        [format!("PUT {ISSUE} HTTP/1.1")]
    );
}

#[tokio::test]
async fn an_empty_answer_is_a_null_body_and_not_a_malformed_one() {
    let server = StubJira::start().await;
    server.answer_with_body("").await;
    let jira = client_for(&server);

    let answer = jira
        .api("GET", ISSUE, None, &CancellationToken::new())
        .await
        .expect("an empty answer is an answer");

    assert_eq!(answer.status, 200);
    assert_eq!(answer.body, serde_json::Value::Null);
}

#[tokio::test]
async fn a_base_url_with_a_trailing_slash_reaches_the_same_path() {
    let server = StubJira::start().await;
    let jira = JiraHttp::new(&format!("{}/", server.base_url()), USER, TOKEN, PATIENT)
        .expect("the client builds");

    jira.api("GET", ISSUE, None, &CancellationToken::new())
        .await
        .expect("the stub answers");

    assert_eq!(
        server.request_lines().await,
        [format!("GET {ISSUE} HTTP/1.1")],
        "one slash, not two"
    );
}

#[tokio::test]
async fn a_refusal_answered_in_html_reaches_the_caller_as_its_status_with_a_null_body() {
    for status in [401, 403] {
        let server = StubJira::start().await;
        server.refuses_in_html_with(status).await;

        let answered = client_for(&server)
            .api("GET", ISSUE, None, &CancellationToken::new())
            .await
            .expect("a refusal is an answer whatever body it carries");

        assert_eq!(
            answered.status, status,
            "jira cloud answers some refusals with an html login page, and the status is the fact a caller must classify"
        );
        assert_eq!(
            answered.body,
            serde_json::Value::Null,
            "an html body parses to nothing, and nothing is what the caller is handed: {}",
            answered.body
        );
    }
}

#[tokio::test]
async fn a_success_whose_body_is_not_json_is_still_malformed() {
    let server = StubJira::start().await;
    server
        .answer_with_body("<html>this is not an issue</html>")
        .await;

    let error = client_for(&server)
        .api("GET", ISSUE, None, &CancellationToken::new())
        .await
        .expect_err("a 2xx that is not json answered nothing a caller can read");

    let said = format!("{error}");
    assert!(
        matches!(error, JiraError::Malformed(_)),
        "a 2xx must parse, so no status excuses the body: {said}"
    );
    assert!(
        said.contains("this is not an issue"),
        "the answered body reached the error, so the status above is what separates it from a refusal: {said}"
    );
}

#[tokio::test]
async fn a_body_that_parses_and_echoes_the_token_is_handed_to_the_caller_with_it_replaced() {
    let server = StubJira::start().await;
    server
        .answer_with_body(&format!(
            r#"{{"key":"IDENT-1","fields":{{"summary":"the site said {TOKEN} out loud"}},"{TOKEN}":"a key it named after the credential"}}"#
        ))
        .await;

    let answered = client_for(&server)
        .api("GET", ISSUE, None, &CancellationToken::new())
        .await
        .expect("the stub answers");

    let whole = answered.body.to_string();
    assert!(
        whole.contains("out loud"),
        "the answered body reached the caller, so the absence below is redaction and not an \
         empty answer: {whole}"
    );
    assert_eq!(
        answered.body["fields"]["summary"],
        format!("the site said {REDACTED} out loud"),
        "a 2xx body is the only thing a receipt and a published bundle are built from, and it \
         is never passed through the error path that redacts"
    );
    assert!(
        !whole.contains(TOKEN),
        "no value and no member name of an answered body may carry the token: {whole}"
    );
}

#[tokio::test]
async fn a_token_a_json_body_must_escape_is_replaced_in_the_value_the_caller_reads() {
    let planted = r#"s3cr3t"quoted"#;
    let server = StubJira::start().await;
    server
        .answer_with_body(
            r#"{"key":"IDENT-1","fields":{"summary":"the site said s3cr3t\"quoted"}}"#,
        )
        .await;
    let jira = JiraHttp::new(server.base_url(), USER, planted, PATIENT).expect("the client builds");

    let answered = jira
        .api("GET", ISSUE, None, &CancellationToken::new())
        .await
        .expect("the stub answers");

    assert_eq!(
        answered.body["fields"]["summary"],
        format!("the site said {REDACTED}"),
        "the token is escaped in the bytes on the wire and unescaped in the value a reader \
         holds, so replacing it in the raw text would leave it in the value: {}",
        answered.body
    );
}

#[tokio::test]
async fn a_request_that_never_left_the_client_says_nothing_was_sent() {
    let server = StubJira::start().await;
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let before = client_for(&server)
        .api("POST", ISSUE, None, &cancelled)
        .await
        .expect_err("a cancelled token sends nothing");
    assert!(
        matches!(before, JiraError::Unconnected(_)),
        "cancelled before the send: {before}"
    );
    assert!(server.request_lines().await.is_empty());

    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = closed.local_addr().unwrap();
    drop(closed);
    let refused = JiraHttp::new(&format!("http://{address}"), USER, TOKEN, PATIENT)
        .unwrap()
        .api("POST", ISSUE, None, &CancellationToken::new())
        .await
        .expect_err("nothing listens on this port");
    assert!(
        matches!(refused, JiraError::Unconnected(_)),
        "a refused connection sent no byte of the request: {refused}"
    );
}
