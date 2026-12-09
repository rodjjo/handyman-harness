//! `GET /events`: the live container-event stream and its filters.
//!
//! Part of the Docker API subset; the router and the shared state live in the parent module.

use super::*;

/// The query `docker events` sends.
#[derive(Debug, Deserialize)]
pub(crate) struct EventsQuery {
    /// `--since`: a time in the past cannot be answered (there is no history), and is refused with a
    /// sentence; "now" is what this stream is.
    #[serde(default)]
    since: Option<String>,
    /// `--until`: the time the stream stops at, which this side can honour.
    #[serde(default)]
    until: Option<String>,
    /// The client's filters (`type`, `event`, `container`), as Docker writes them: a JSON object of lists.
    #[serde(default)]
    filters: Option<String>,
}

/// `GET /events` — `docker events`: what happens to containers **while the client is connected**.
///
/// The stream is live, and that is the honest shape of it: a container does not survive the harness
/// (requirement 4), so there is no history to replay, and the harness keeps none. Each event is one JSON
/// object on its own line (`application/json`), which is what the client reads, and only the workspace the
/// connection is scoped to is streamed — a socket knows its workspace, and the admin port takes one per
/// request, like every other route.
pub(crate) async fn events(State(admin): State<Arc<Admin>>, headers: HeaderMap, Query(query): Query<EventsQuery>) -> Response {
    let workspace = match admin.workspace_for(&headers) {
        Ok(workspace) => workspace,
        Err(response) => return response,
    };
    let filters = match EventFilters::parse(query.filters.as_deref()) {
        Ok(filters) => filters,
        Err(sentence) => return bad_request(&sentence),
    };
    // `docker events --since` asks for what already happened. Nothing here is kept — a container does not
    // survive the harness (requirement 4) — so a past time is a sentence rather than an empty stream that
    // would look like a quiet deployment.
    let since: Option<String> = match query.since.as_deref().map(str::trim).filter(|since| !since.is_empty()) {
        Some(since) if !is_now(since) => {
            return bad_request(&format!(
                "`--since={since}` cannot be answered: this harness keeps **no** event history (a container does not survive \
                 it), so only what happens while the client is connected can be streamed"
            ))
        }
        _ => None,
    };
    // `--until` is a time the stream stops at, which is a thing this side **can** do.
    let until = query
        .until
        .as_deref()
        .map(str::trim)
        .filter(|until| !until.is_empty())
        .and_then(parse_event_time);
    let receiver = admin.manager.subscribe();
    let mine = workspace.reference.id.clone();
    let stream = futures::stream::unfold((receiver, mine, since, until, filters), |(mut receiver, mine, since, until, filters)| async move {
        loop {
            // A poll rather than a plain `recv`: `--until` is a deadline, and a quiet deployment would
            // otherwise never wake up to notice it.
            let received = match until {
                Some(_) => match tokio::time::timeout(Duration::from_millis(250), receiver.recv()).await {
                    Ok(received) => Some(received),
                    Err(_) => None,
                },
                None => Some(receiver.recv().await),
            };
            if let Some(deadline) = until {
                if chrono::Utc::now() >= deadline {
                    return None;
                }
            }
            match received {
                Some(Ok(event)) => {
                    // Another workspace's events are not this connection's business.
                    if event.workspace != mine {
                        continue;
                    }
                    if let Some(since) = &since {
                        if event.time.as_str() < since.as_str() {
                            continue;
                        }
                    }
                    if !filters.matches(&event) {
                        continue;
                    }
                    let line = event_line(&event);
                    return Some((
                        Ok::<_, std::io::Error>(axum::body::Bytes::from(line)),
                        (receiver, mine, since, until, filters),
                    ));
                }
                // A slow client missed some events; it is news, not work, so the stream carries on.
                Some(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
                Some(Err(tokio::sync::broadcast::error::RecvError::Closed)) => return None,
                // A `--until` poll that found nothing: the deadline above is what ends the stream.
                None => continue,
            }
        }
    });
    // No `content-length` can be known: this answer does not end until the client goes away.
    (
        StatusCode::OK,
        [("content-type", "application/json")],
        Body::from_stream(stream),
    )
        .into_response()
}

/// The `filters` a client sends, in Docker's own shape: `{"type":["container"],"event":["start"],
/// "container":["web"]}`, each key mapping to one value or a list of them (`docker events` writes an
/// object of booleans for the `type` filter in some versions, which is why both are read).
#[derive(Debug, Default, Clone)]
pub(crate) struct EventFilters {
    /// Event types: only `container` exists here, and asking for another type yields nothing rather than
    /// an error — there simply are no such events.
    types: Vec<String>,
    /// Actions (`start`, `die`, `health_status`, …).
    events: Vec<String>,
    /// Container names or ids, by prefix as Docker allows.
    containers: Vec<String>,
}

impl EventFilters {
    fn parse(filters: Option<&str>) -> Result<EventFilters, String> {
        let Some(text) = filters.map(str::trim).filter(|text| !text.is_empty() && *text != "{}") else {
            return Ok(EventFilters::default());
        };
        let value: serde_json::Value = serde_json::from_str(text)
            .map_err(|err| format!("the event filters ('{text}') are not JSON: {err}"))?;
        let Some(object) = value.as_object() else {
            return Err(format!("the event filters ('{text}') are not an object"));
        };
        let mut filters = EventFilters::default();
        for (key, value) in object {
            let values = match value {
                serde_json::Value::Array(values) => values
                    .iter()
                    .filter_map(|value| value.as_str().map(str::to_string))
                    .collect::<Vec<_>>(),
                // `{"type":{"container":true}}` is the shape one client version writes.
                serde_json::Value::Object(flags) => flags
                    .iter()
                    .filter(|(_, flag)| flag.as_bool().unwrap_or(false))
                    .map(|(name, _)| name.clone())
                    .collect(),
                serde_json::Value::String(single) => vec![single.clone()],
                _ => Vec::new(),
            };
            match key.as_str() {
                "type" => filters.types.extend(values),
                "event" => filters.events.extend(values),
                "container" => filters.containers.extend(values),
                other => {
                    return Err(format!(
                        "the event filter '{other}' is not one this build reads (type, event, container)"
                    ))
                }
            }
        }
        Ok(filters)
    }

    /// Whether an event passes. An empty list is "no opinion", which is what the client means by leaving
    /// the key out.
    fn matches(&self, event: &harness_docker_containers::ContainerEvent) -> bool {
        if !self.types.is_empty() && !self.types.iter().any(|kind| kind.eq_ignore_ascii_case("container")) {
            return false;
        }
        if !self.events.is_empty() {
            // Docker's action for a health change is `health_status` with the state in an attribute; this
            // build's action spells both (`health_status: healthy`), so the bare name matches its states.
            let matched = self.events.iter().any(|wanted| {
                event.action.eq_ignore_ascii_case(wanted)
                    || event.action.to_ascii_lowercase().starts_with(&format!("{}:", wanted.to_ascii_lowercase()))
            });
            if !matched {
                return false;
            }
        }
        if !self.containers.is_empty() {
            let matched = self.containers.iter().any(|wanted| {
                event.name == *wanted
                    || event.id == *wanted
                    || (wanted.len() >= 1 && event.id.starts_with(wanted.as_str()))
            });
            if !matched {
                return false;
            }
        }
        true
    }
}

/// Whether a `--since` value means "from now": absent, `0`, or a time that is not in the past.
pub(crate) fn is_now(since: &str) -> bool {
    if since == "0" || since.eq_ignore_ascii_case("now") {
        return true;
    }
    match parse_event_time(since) {
        Some(time) => time >= chrono::Utc::now(),
        None => false,
    }
}

/// A `docker events` time: Unix seconds (with or without a fraction) or an RFC 3339 stamp.
pub(crate) fn parse_event_time(text: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    if let Ok(seconds) = text.parse::<i64>() {
        return chrono::DateTime::from_timestamp(seconds, 0);
    }
    chrono::DateTime::parse_from_rfc3339(text).ok().map(|time| time.with_timezone(&chrono::Utc))
}

/// One event in the shape `docker events` reads.
pub(crate) fn event_line(event: &harness_docker_containers::ContainerEvent) -> String {
    let seconds = chrono::DateTime::parse_from_rfc3339(&event.time)
        .map(|time| time.timestamp())
        .unwrap_or(0);
    let mut attributes = serde_json::Map::new();
    attributes.insert("name".to_string(), json!(event.name));
    attributes.insert("workspace".to_string(), json!(event.workspace));
    if let Some(exit) = event.exit {
        attributes.insert("exitCode".to_string(), json!(exit.to_string()));
    }
    json!({
        "Type": "container",
        "Action": event.action,
        "id": event.id,
        "Actor": { "ID": event.id, "Attributes": attributes },
        "time": seconds,
        "timeNano": seconds.saturating_mul(1_000_000_000),
    })
    .to_string()
        + "\n"
}
