use crate::effect::{
    AdapterError, AuthorizedEffect, Effect, EffectContext, EffectError, EffectOutcome, EffectPhase,
    Executor, FromStepParams, ObservedState, StepParams,
};
use crate::jira::JiraError;
use fiddle_core::{EffectName, JIRA_ISSUE_FILED};
use serde_json::{json, Value};

const SEARCH: &str = "/rest/api/3/search/jql";
const CREATE: &str = "/rest/api/3/issue";
const ISSUE: &str = "/rest/api/3/issue/";
const KEY_FIELD: &str = "key";
const FILED: &str = "filed";
const CLAIMED_AT: &str = "claimed_at_ms";
const PAGE_WALK_BOUND: usize = 1000;

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub struct FiledIssue {
    pub key: String,
    pub marker: String,
}

impl ObservedState for FiledIssue {
    type Value = FiledIssue;

    fn describe(&self) -> String {
        format!("issue {} carries the marker {}", self.key, self.marker)
    }

    fn reference(&self) -> Option<String> {
        Some(self.key.clone())
    }

    fn into_value(self) -> FiledIssue {
        self
    }
}

#[derive(Effect)]
#[effect(
    name = JIRA_ISSUE_FILED,
    minimum = "automatic",
    target = "{project_key}/{marker}",
    state = FiledIssue,
    error = JiraError
)]
pub struct FileVerdict {
    #[payload]
    cve: String,
    #[payload]
    severity: String,
    #[payload]
    package: String,
    #[payload]
    rationale: String,
    #[payload]
    label: String,
    project_key: String,
    issue_type: String,
    anchor: String,
    marker: String,
}

impl FromStepParams for FileVerdict {
    fn from_params(_executor: &Executor<'_>, _params: &StepParams) -> Result<Self, EffectError> {
        Err(EffectError::Unbuildable {
            kind: EffectName::shipped(JIRA_ISSUE_FILED),
            reason: "a step carries no advisory, no package and no rationale, so this operation \
                     is built by the capability that holds the verdict and never from a step"
                .to_string(),
        })
    }
}

impl FileVerdict {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        cve: String,
        severity: String,
        package: String,
        rationale: String,
        label: String,
        project_key: String,
        issue_type: String,
        anchor: String,
        marker: String,
    ) -> Self {
        Self {
            cve,
            severity,
            package,
            rationale,
            label,
            project_key,
            issue_type,
            anchor,
            marker,
        }
    }

    pub fn marker(&self) -> &str {
        &self.marker
    }

    pub fn anchor(&self) -> &str {
        &self.anchor
    }

    fn claim_path(&self) -> String {
        format!(
            "{ISSUE}{}/properties/{}",
            encoded(&self.anchor),
            encoded(&self.marker)
        )
    }

    fn claim(&self, filed: Option<&str>) -> Value {
        match filed {
            None => json!({"marker": self.marker}),
            Some(key) => json!({"marker": self.marker, FILED: key}),
        }
    }

    fn claiming(&self, at_ms: u64) -> Value {
        json!({"marker": self.marker, CLAIMED_AT: at_ms})
    }

    fn jql(&self) -> String {
        format!(
            "project = {} AND labels = {}",
            self.project_key, self.marker
        )
    }

    fn summary(&self) -> String {
        format!("{}: {} in {}", self.severity, self.cve, self.package)
    }

    fn body(&self) -> Value {
        json!({
            "fields": {
                "project": {"key": self.project_key},
                "issuetype": {"name": self.issue_type},
                "summary": self.summary(),
                "labels": [self.label.clone(), self.marker.clone()],
                "description": described(&self.rationale),
            },
            "properties": [{"key": self.marker, "value": self.claim(None)}],
        })
    }

    async fn every_issue_carrying_the_marker(
        &self,
        ctx: &EffectContext,
    ) -> Result<Vec<FiledIssue>, JiraError> {
        let client = ctx.jira_client()?;
        let jql = self.jql();
        let mut found = Vec::new();
        let mut token: Option<String> = None;

        for _ in 0..PAGE_WALK_BOUND {
            let answered = client
                .api(
                    "GET",
                    &search_path(&jql, token.as_deref()),
                    None,
                    &ctx.cancel,
                )
                .await?;
            if !(200..300).contains(&answered.status) {
                return Err(refused(
                    answered.status,
                    client.quoted(&answered.body).as_deref(),
                ));
            }
            let page = answered.body["issues"].as_array().ok_or_else(|| {
                JiraError::Malformed(format!(
                    "a search for `{jql}` answered {} and no `issues` array",
                    answered.status
                ))
            })?;
            for issue in page {
                found.push(self.filed(issue)?);
            }
            match answered.body["nextPageToken"].as_str() {
                None => return Ok(found),
                Some(next) => token = Some(next.to_string()),
            }
        }

        Err(JiraError::Malformed(format!(
            "a search for `{jql}` offered a further page after {PAGE_WALK_BOUND} of them, and a \
             count taken from part of a result is a floor and never a total"
        )))
    }

    async fn claimed(&self, ctx: &EffectContext) -> Result<Option<Value>, JiraError> {
        let client = ctx.jira_client()?;
        let answered = client
            .api("GET", &self.claim_path(), None, &ctx.cancel)
            .await?;
        match answered.status {
            404 => Ok(None),
            200 => match answered.body.get("value") {
                Some(value) if !value.is_null() => Ok(Some(value.clone())),
                _ => Err(JiraError::Malformed(format!(
                    "the ledger issue `{}` answered 200 for the claim `{}` and no `value`",
                    self.anchor, self.marker
                ))),
            },
            status => Err(refused(status, client.quoted(&answered.body).as_deref())),
        }
    }

    async fn one_issue_carrying_the_marker(
        &self,
        ctx: &EffectContext,
    ) -> Result<Option<FiledIssue>, JiraError> {
        let mut found = self.every_issue_carrying_the_marker(ctx).await?;
        match found.len() {
            0 => Ok(None),
            1 => Ok(found.pop()),
            count => Err(JiraError::Ambiguous {
                marker: self.marker.clone(),
                count,
            }),
        }
    }

    fn filed(&self, issue: &Value) -> Result<FiledIssue, JiraError> {
        match issue["key"].as_str() {
            Some(key) => Ok(FiledIssue {
                key: key.to_string(),
                marker: self.marker.clone(),
            }),
            None => Err(JiraError::Malformed(format!(
                "a search for `{}` answered an issue with no `key`",
                self.jql()
            ))),
        }
    }

    async fn inspect(&self, ctx: &EffectContext) -> Result<Option<FiledIssue>, JiraError> {
        let Some(claim) = self.claimed(ctx).await? else {
            return self.one_issue_carrying_the_marker(ctx).await;
        };
        if let Some(key) = claim[FILED].as_str() {
            return Ok(Some(FiledIssue {
                key: key.to_string(),
                marker: self.marker.clone(),
            }));
        }
        match self.one_issue_carrying_the_marker(ctx).await? {
            Some(found) => Ok(Some(found)),
            None => Err(JiraError::Claimed {
                anchor: self.anchor.clone(),
                marker: self.marker.clone(),
                claimed_at_ms: claim[CLAIMED_AT].as_u64(),
            }),
        }
    }

    async fn apply(
        &self,
        ctx: &EffectContext,
        _authorized: &AuthorizedEffect<Self>,
    ) -> Result<(), JiraError> {
        let client = ctx.jira_client()?;
        let claimed_at_ms = now_ms().ok_or_else(|| {
            JiraError::NotSent(
                "the clock reads before 1970, so no claim time could be written and no claim \
                 or create was sent"
                    .to_string(),
            )
        })?;
        let unclaimed = match client
            .api(
                "PUT",
                &self.claim_path(),
                Some(&self.claiming(claimed_at_ms)),
                &ctx.cancel,
            )
            .await
        {
            Ok(claimed) if (200..300).contains(&claimed.status) => None,
            Ok(claimed) => {
                Some(self.unclaimable(claimed.status, client.quoted(&claimed.body).as_deref()))
            }
            Err(failed) => Some(failed),
        };
        if let Some(cause) = unclaimed {
            self.withdrawn(ctx).await;
            return Err(self.unclaimed(cause));
        }

        let answered = match client
            .api("POST", CREATE, Some(&self.body()), &ctx.cancel)
            .await
        {
            Ok(answered) => answered,
            Err(failed) => {
                let sent = self.sent(failed);
                if sent.outcome(EffectPhase::Apply) == EffectOutcome::NotCommitted {
                    self.withdrawn(ctx).await;
                }
                return Err(sent);
            }
        };
        if answered.status != 201 {
            let quoted = client.quoted(&answered.body);
            let refusal = refused(answered.status, quoted.as_deref());
            if refusal.outcome(EffectPhase::Apply) == EffectOutcome::NotCommitted {
                self.withdrawn(ctx).await;
                return Err(refusal);
            }
            let spoken = quoted
                .map(|spoken| format!(": {spoken}"))
                .unwrap_or_default();
            return Err(JiraError::SentUnsettled {
                marker: self.marker.clone(),
                said: match answered.status {
                    408 => format!("the site timed it out with HTTP 408{spoken}"),
                    status => format!("the site answered HTTP {status}{spoken}"),
                },
            });
        }

        let Some(key) = answered.body[KEY_FIELD].as_str().map(String::from) else {
            return Err(JiraError::Malformed(format!(
                "a create in `{}` answered 201 and no `key`, so the claim on `{}` names no issue",
                self.project_key, self.anchor
            )));
        };
        let recorded = client
            .api(
                "PUT",
                &self.claim_path(),
                Some(&self.claim(Some(&key))),
                &ctx.cancel,
            )
            .await;
        self.recorded(key, recorded)
    }

    fn recorded(
        &self,
        key: String,
        recorded: Result<crate::jira::http::JiraResponse, JiraError>,
    ) -> Result<(), JiraError> {
        let cause = match recorded {
            Ok(answered) if (200..300).contains(&answered.status) => return Ok(()),
            Ok(answered) => format!("HTTP {}", answered.status),
            Err(failed) => failed.to_string(),
        };
        Err(JiraError::Unrecorded {
            key,
            anchor: self.anchor.clone(),
            cause,
        })
    }

    async fn withdrawn(&self, ctx: &EffectContext) {
        if let Ok(client) = ctx.jira_client() {
            let _ = client
                .api("DELETE", &self.claim_path(), None, &ctx.cancel)
                .await;
        }
    }

    fn sent(&self, failed: JiraError) -> JiraError {
        match failed {
            JiraError::Unconnected(_) => failed,
            lost => JiraError::SentUnsettled {
                marker: self.marker.clone(),
                said: format!("no answer arrived: {lost}"),
            },
        }
    }

    fn unclaimed(&self, cause: JiraError) -> JiraError {
        JiraError::Unclaimed {
            anchor: self.anchor.clone(),
            cause: cause.to_string(),
        }
    }

    fn unclaimable(&self, status: u16, quoted: Option<&str>) -> JiraError {
        match status {
            404 => JiraError::Absent {
                key: self.anchor.clone(),
            },
            status => refused(status, quoted),
        }
    }
}

fn now_ms() -> Option<u64> {
    since_the_epoch(std::time::SystemTime::now())
}

fn since_the_epoch(at: std::time::SystemTime) -> Option<u64> {
    at.duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| u64::try_from(elapsed.as_millis()).ok())
        .filter(|ms| *ms > 0)
}

fn search_path(jql: &str, token: Option<&str>) -> String {
    let mut path = format!("{SEARCH}?jql={}&fields={KEY_FIELD}", encoded(jql));
    if let Some(token) = token {
        path.push_str(&format!("&nextPageToken={}", encoded(token)));
    }
    path
}

fn encoded(raw: &str) -> String {
    let mut written = String::with_capacity(raw.len());
    for byte in raw.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                written.push(*byte as char)
            }
            byte => written.push_str(&format!("%{byte:02X}")),
        }
    }
    written
}

fn described(rationale: &str) -> Value {
    json!({
        "type": "doc",
        "version": 1,
        "content": [
            {"type": "paragraph", "content": [{"type": "text", "text": rationale}]}
        ]
    })
}

fn refused(status: u16, quoted: Option<&str>) -> JiraError {
    let said = match quoted {
        Some(spoken) => format!("HTTP {status}: {spoken}"),
        None => format!("HTTP {status}"),
    };
    match status {
        401 => JiraError::Unauthorized { status },
        403 => JiraError::Forbidden { status },
        429 => JiraError::RateLimited(said),
        408 => JiraError::TimedOut(said),
        500..=599 => JiraError::Unreachable(said),
        400..=499 => JiraError::Refused(said),
        _ => JiraError::Malformed(said),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::effect::IntegrationOperation;

    const STATUSES: [(u16, EffectOutcome); 16] = [
        (400, EffectOutcome::NotCommitted),
        (401, EffectOutcome::NotCommitted),
        (403, EffectOutcome::NotCommitted),
        (404, EffectOutcome::NotCommitted),
        (405, EffectOutcome::NotCommitted),
        (408, EffectOutcome::Unknown),
        (409, EffectOutcome::NotCommitted),
        (413, EffectOutcome::NotCommitted),
        (415, EffectOutcome::NotCommitted),
        (422, EffectOutcome::NotCommitted),
        (429, EffectOutcome::NotCommitted),
        (500, EffectOutcome::Unknown),
        (502, EffectOutcome::Unknown),
        (503, EffectOutcome::Unknown),
        (504, EffectOutcome::Unknown),
        (302, EffectOutcome::Unknown),
    ];

    #[test]
    fn a_create_the_site_refuses_is_not_sent_and_an_answer_that_can_follow_a_commit_is_unknown() {
        for (status, expected) in STATUSES {
            assert_eq!(
                refused(status, None).outcome(EffectPhase::Apply),
                expected,
                "HTTP {status}"
            );
        }
        for outcome in [EffectOutcome::NotCommitted, EffectOutcome::Unknown] {
            assert!(
                STATUSES.iter().any(|(_, expected)| *expected == outcome),
                "the table holds {outcome:?}, so it cannot pass with every status mapped alike"
            );
        }
    }

    #[test]
    fn a_key_that_could_not_be_recorded_after_the_create_is_unknown_whatever_the_cause() {
        for cause in [
            JiraError::Unconnected("cancelled before the request was sent".into()),
            JiraError::Unconnected("connection refused".into()),
            JiraError::Unreachable("connection reset".into()),
        ] {
            let said = cause.to_string();
            let unrecorded = verdict()
                .recorded("IDENT-7".to_string(), Err(cause))
                .unwrap_err();
            assert_eq!(
                unrecorded.outcome(EffectPhase::Apply),
                EffectOutcome::Unknown,
                "{unrecorded}"
            );
            assert_eq!(
                unrecorded.to_string(),
                format!(
                    "issue IDENT-7 was created and the claim on `IDENT-1` could not be given its \
                     key: {said}"
                )
            );
        }
    }

    #[test]
    fn a_clock_before_1970_names_no_claim_time() {
        let before = std::time::UNIX_EPOCH - std::time::Duration::from_secs(1);
        assert_eq!(since_the_epoch(before), None);
        assert_eq!(since_the_epoch(std::time::UNIX_EPOCH), None);
        assert_eq!(
            since_the_epoch(std::time::UNIX_EPOCH + std::time::Duration::from_millis(1_000)),
            Some(1_000)
        );
    }

    #[test]
    fn a_create_that_never_connected_is_not_sent_and_any_other_lost_answer_is_unsettled() {
        let unconnected = verdict().sent(JiraError::Unconnected("connection refused".into()));
        assert_eq!(
            unconnected.outcome(EffectPhase::Apply),
            EffectOutcome::NotCommitted,
            "{unconnected}"
        );
        let lost = verdict().sent(JiraError::Unreachable("connection reset".into()));
        assert_eq!(
            lost.outcome(EffectPhase::Apply),
            EffectOutcome::Unknown,
            "{lost}"
        );
        assert_eq!(
            lost.to_string(),
            "the create was sent and no answer arrived: the site could not be reached: \
             connection reset, so whether an issue carries `fx-abc123` is unknown until one \
             can be read"
        );
    }

    #[test]
    fn a_claim_that_was_not_written_sent_no_create_whatever_the_site_answered() {
        for cause in [
            refused(503, Some("the site is down")),
            refused(400, None),
            JiraError::Unreachable("connection reset".to_string()),
        ] {
            let unclaimed = verdict().unclaimed(cause);
            assert_eq!(
                unclaimed.outcome(EffectPhase::Apply),
                EffectOutcome::NotCommitted,
                "{unclaimed}"
            );
            assert!(unclaimed.to_string().contains("IDENT-1"), "{unclaimed}");
        }
    }

    fn verdict() -> FileVerdict {
        FileVerdict::new(
            "CVE-2025-1".to_string(),
            "high".to_string(),
            "acme-parser".to_string(),
            "the advisory reaches this build".to_string(),
            "security".to_string(),
            "IDENT".to_string(),
            "Task".to_string(),
            "IDENT-1".to_string(),
            "fx-abc123".to_string(),
        )
    }

    #[test]
    fn the_target_names_the_project_and_the_marker_the_search_selects_on() {
        assert_eq!(IntegrationOperation::target(&verdict()), "IDENT/fx-abc123");
    }

    #[test]
    fn the_payload_carries_the_words_a_reader_judges_and_never_the_marker() {
        let said = IntegrationOperation::payload(&verdict());
        assert_eq!(
            said,
            r#"{"cve":"CVE-2025-1","label":"security","package":"acme-parser","rationale":"the advisory reaches this build","severity":"high"}"#,
            "the derive writes the payload from the marked fields alone"
        );
        assert!(
            !said.contains("fx-abc123"),
            "the marker is identity and not payload, so re-filing the same verdict under a new \
             marker is a new effect and not a diverged payload: {said}"
        );
    }

    #[test]
    fn the_search_selects_on_the_project_and_the_marker_together() {
        assert_eq!(verdict().jql(), "project = IDENT AND labels = fx-abc123");
    }

    #[test]
    fn a_query_reaches_the_site_percent_encoded_so_no_space_ends_the_request_line() {
        let path = search_path("project = IDENT AND labels = fx-abc123", None);
        assert_eq!(
            path,
            "/rest/api/3/search/jql?jql=project%20%3D%20IDENT%20AND%20labels%20%3D%20fx-abc123\
             &fields=key"
        );
        assert!(
            !path.contains(' '),
            "a space in a request line ends the target, so the site would read a different \
             query from the one asked: {path}"
        );
    }

    #[test]
    fn a_page_token_rides_the_next_request_beside_the_same_query() {
        let path = search_path("labels = fx-abc123", Some("tok-1"));
        assert_eq!(
            path,
            "/rest/api/3/search/jql?jql=labels%20%3D%20fx-abc123&fields=key&nextPageToken=tok-1"
        );
    }

    #[test]
    fn every_page_of_the_walk_asks_for_the_key_the_site_answers_only_when_asked() {
        for path in [
            search_path("labels = fx-abc123", None),
            search_path("labels = fx-abc123", Some("tok-1")),
        ] {
            assert!(
                path.contains("&fields=key"),
                "MEASURED 2026-08-28 against snplow.atlassian.net: a search naming no fields \
                 answers each issue carrying an id alone. Page two is read the same way as \
                 page one, so a parameter set on the first request and dropped on the next \
                 refuses on the first match of page two: {path}"
            );
        }
    }

    #[test]
    fn the_claim_names_the_marker_and_takes_the_key_only_once_the_create_answered_one() {
        let verdict = verdict();
        assert_eq!(verdict.claim(None), json!({"marker": "fx-abc123"}));
        assert_eq!(
            verdict.claim(Some("IDENT-7")),
            json!({"marker": "fx-abc123", "filed": "IDENT-7"}),
            "a claim carrying no key is an unresolved outcome and a claim carrying one is a \
             filed ticket, so the two must not read the same"
        );
        assert_eq!(
            verdict.claim_path(),
            "/rest/api/3/issue/IDENT-1/properties/fx-abc123",
            "the claim is read off the ledger issue by a direct read, which MEASURED \
             2026-08-28 is immediately consistent, and never through the lagging index"
        );
    }

    #[test]
    fn the_marker_and_the_label_both_ride_the_create_and_no_later_edit_carries_them() {
        let body = verdict().body();
        assert_eq!(body["fields"]["labels"], json!(["security", "fx-abc123"]));
        assert_eq!(body["fields"]["project"]["key"], "IDENT");
        assert_eq!(body["fields"]["summary"], "high: CVE-2025-1 in acme-parser");
        assert_eq!(
            body["fields"]["description"]["content"][0]["content"][0]["text"],
            "the advisory reaches this build",
            "the rationale reaches a person as a document the site renders"
        );
        assert_eq!(
            body["fields"]["issuetype"]["name"], "Task",
            "MEASURED 2026-08-28: createmeta for ISP and Task names issuetype required, so a \
             create that omits it is refused before it files anything: {body}"
        );
        assert_eq!(
            body["properties"],
            json!([{"key": "fx-abc123", "value": {"marker": "fx-abc123"}}]),
            "the create stamps the claim on the issue it makes, so a candidate a later search \
             offers can be confirmed by a direct read rather than trusted from the index"
        );
    }

    #[test]
    fn each_status_a_write_or_a_search_cannot_read_reaches_the_failure_that_names_it() {
        let cases = [
            (401, "the site refused the credential with 401"),
            (403, "the credential may not read this issue: 403"),
            (
                429,
                "the site limited this request and it can be sent again: HTTP 429",
            ),
            (500, "the site could not be reached: HTTP 500"),
            (503, "the site could not be reached: HTTP 503"),
            (
                408,
                "the site timed the request out, so it cannot say whether the write landed: \
                 HTTP 408",
            ),
            (
                400,
                "the site refused the request, so it wrote nothing: HTTP 400",
            ),
            (
                404,
                "the site refused the request, so it wrote nothing: HTTP 404",
            ),
            (
                302,
                "the site answered with something that is not an issue: HTTP 302",
            ),
        ];
        for (status, expected) in cases {
            assert_eq!(
                format!("{}", refused(status, None)),
                expected,
                "HTTP {status} must read as the failure that names it"
            );
        }
    }

    #[test]
    fn an_issue_a_search_answered_without_a_key_is_refused_and_never_counted() {
        let verdict = verdict();
        assert!(
            verdict
                .filed(&json!({"fields": {"labels": ["fx-abc123"]}}))
                .is_err(),
            "an answer with no key cannot be a receipt's external reference, so counting it \
             would report a match nothing can be read back from"
        );
        assert_eq!(
            verdict
                .filed(&json!({"key": "IDENT-7"}))
                .expect("an answered key is read")
                .key,
            "IDENT-7"
        );
    }
}
