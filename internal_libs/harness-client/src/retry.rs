//! The harness's rule for a provider request that failed **before it was answered**.
//!
//! A provider is a service on the other end of a socket, and sockets fail: a laptop's wifi moves, a
//! proxy restarts, a container is rescheduled, an endpoint is briefly overloaded. None of that is the
//! model refusing to answer, and none of it should end a turn with
//! `http error: error sending request for url (…)` — which is what it used to do, because the harness
//! made exactly one attempt.
//!
//! The rule, in the operator's words: *"retry with 5 seconds of interval first, then 10 seconds, then
//! 20 seconds and keep trying every 1 minute after that."* So: [`RetrySchedule::default`] is 5 s, 10 s,
//! 20 s, then a minute each time, for ever — a provider that is down is retried until it comes back or
//! the operator stops the turn. Two things make "for ever" safe:
//!
//! * **Only a failure to reach a complete answer is retried** ([`ClientError::is_retryable`]): a
//!   refused socket, a timeout, a request that died in transport — and a response body that stopped
//!   mid-flight (`error decoding response body`), because the headers are not the answer. A response
//!   of any kind — 200, 401, 404, a 400 that means "context too long", a 500, a body that arrives
//!   whole but will not parse — is *not* repeated: the second attempt would send the same request and
//!   read the same answer, and a turn that waited for ever on a broken provider would hide the break.
//! * **The caller polls [`retry_request`] inside its own `select!`**, so a **stop** abandons the
//!   attempt and the wait with it. Nothing here holds a cancellation handle: dropping the future is the
//!   cancellation, which is why the harness's Stop button is felt during a one-minute wait rather than
//!   after it.
//!
//! Every provider path goes through this one function — the turn's streamed request, compaction's
//! summarizer and the goal monitor — so "the harness retries" is one behaviour with one schedule, not
//! a per-caller opinion.

use std::future::Future;
use std::time::Duration;

use crate::client::ClientError;

/// How long the harness waits before the 2nd, 3rd and 4th attempt: 5 s, 10 s, 20 s.
pub const RETRY_DELAYS_SECS: [u64; 3] = [5, 10, 20];

/// How long it waits before every attempt after those: a minute each time, for ever.
pub const RETRY_INTERVAL_SECS: u64 = 60;

/// The waits between attempts, and how long they are after the third.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetrySchedule {
    /// The wait before attempt 2, 3 and 4 (5 s, 10 s, 20 s by default).
    pub delays: [Duration; 3],
    /// The wait before attempt 5 and every one after it (a minute by default).
    pub interval: Duration,
}

impl Default for RetrySchedule {
    fn default() -> Self {
        RetrySchedule {
            delays: [
                Duration::from_secs(RETRY_DELAYS_SECS[0]),
                Duration::from_secs(RETRY_DELAYS_SECS[1]),
                Duration::from_secs(RETRY_DELAYS_SECS[2]),
            ],
            interval: Duration::from_secs(RETRY_INTERVAL_SECS),
        }
    }
}

impl RetrySchedule {
    /// The wait before attempt `attempt + 1`, where `attempt` counts the failures so far (1-based):
    /// 5 s after the first, 10 s after the second, 20 s after the third, a minute after each of the
    /// rest.
    pub fn delay(&self, attempt: u32) -> Duration {
        match attempt {
            0 | 1 => self.delays[0],
            2 => self.delays[1],
            3 => self.delays[2],
            _ => self.interval,
        }
    }

    /// The same rule with no waits at all.
    ///
    /// For a test that is about the **rule** — how many attempts, which failures, what the caller is
    /// told — rather than about the clock: a test that sleeps fifteen seconds to prove the schedule is
    /// a test nobody keeps running. The schedule itself is asserted on [`RetrySchedule::default`].
    pub fn immediate() -> Self {
        RetrySchedule { delays: [Duration::ZERO; 3], interval: Duration::ZERO }
    }
}

/// Try `attempt` until it is answered, retrying a **connection** failure on `schedule`.
///
/// * `attempt` performs one request. It is called again only when the error is retryable.
/// * `on_retry` is told about each failure that is going to be retried — the error, which attempt it
///   was, and how long the wait will be — so the caller can log it and tell the operator. It is not a
///   hook for *deciding*: that is [`ClientError::is_retryable`], one rule for every provider path.
///
/// A caller with a stop signal wraps this in its own `select!`; dropping the future drops the attempt
/// (and the sleep) with it. A caller without one — compaction's summarizer, which is not a turn — just
/// awaits it.
pub async fn retry_request<T, F, Fut, R>(
    schedule: RetrySchedule,
    mut attempt: F,
    mut on_retry: R,
) -> Result<T, ClientError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, ClientError>>,
    R: FnMut(&ClientError, u32, Duration),
{
    let mut failures: u32 = 0;
    loop {
        match attempt().await {
            Ok(value) => return Ok(value),
            Err(err) if err.is_retryable() => {
                failures += 1;
                let delay = schedule.delay(failures);
                on_retry(&err, failures, delay);
                tokio::time::sleep(delay).await;
            }
            Err(err) => return Err(err),
        }
    }
}

/// The one sentence every retry logs, so the turn's request, the goal monitor and compaction's
/// summarizer say the same thing in the operator's log.
pub fn retry_note(err: &ClientError, attempt: u32, delay: Duration) -> String {
    format!(
        "the provider could not be reached (attempt {attempt}): {err}; retrying in {}s",
        delay.as_secs_f32()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The operator's schedule, exactly: five seconds, ten, twenty, then a minute each time.
    #[test]
    fn the_schedule_is_five_ten_twenty_then_a_minute() {
        let schedule = RetrySchedule::default();
        assert_eq!(RETRY_DELAYS_SECS, [5, 10, 20]);
        assert_eq!(
            (1..=6).map(|attempt| schedule.delay(attempt).as_secs()).collect::<Vec<_>>(),
            vec![5, 10, 20, 60, 60, 60],
            "and it does not stop: the sixth wait is the same minute as the fourth",
        );
    }

    /// Which failures are worth another attempt: the request never got an answer.
    #[test]
    fn only_a_failure_to_reach_the_provider_is_retryable() {
        // A real transport failure, not a fabricated one: nothing listens on port 1.
        let refused = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime")
            .block_on(async {
                reqwest::Client::new()
                    .post("http://127.0.0.1:1/v1/chat/completions")
                    .send()
                    .await
                    .expect_err("nothing listens on port 1")
            });
        assert!(ClientError::Http(refused).is_retryable(), "a refused connection is retried");

        // and **no status is**: a response is the provider answering, and repeating the request gets
        // the same answer. 500 included — a server-side error is the provider saying it is broken, and
        // an unbounded wait on it would hide that (a scripted test whose fake provider ran out of
        // responses hung the suite until this line was drawn here). 400 matters most of all: it is also
        // how a context overflow arrives, and that has its own recovery.
        for status in [200, 400, 401, 403, 404, 408, 409, 422, 429, 500, 502, 503, 504] {
            assert!(
                !ClientError::AgentStatus(status, String::new()).is_retryable(),
                "http {status} is the provider's answer, not a connection failure",
            );
        }
        assert!(!ClientError::ContextOverflow(400, String::new()).is_retryable());
        assert!(!ClientError::NoToolsAvailable.is_retryable());
        assert!(!ClientError::EmptyResponse("id".to_string()).is_retryable());
    }

    /// A body that **stops mid-flight** is not an answer. reqwest reports the response-headers-
    /// arrived-then-the-socket-died case as `error decoding response body`, and that is one of the
    /// operator's reports — the harness used to end the turn on it. It is retried, and the words
    /// they saw are pinned here.
    #[tokio::test]
    async fn a_body_that_stops_mid_flight_is_retryable() {
        // A server that promises more bytes than it sends and then hangs up.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a listener");
        let addr = listener.local_addr().expect("the address");
        let server = std::thread::spawn(move || {
            use std::io::{Read, Write};
            let mut buf = [0u8; 4096];
            let (mut socket, _) = listener.accept().expect("the connection");
            let _ = socket.read(&mut buf);
            let _ = socket.write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 100\r\nconnection: close\r\n\r\nhalf",
            );
            let _ = socket.flush();
        });

        let error = reqwest::Client::new()
            .post(format!("http://{addr}/v1/chat/completions"))
            .body("{}")
            .send()
            .await
            .expect("the headers are an answer")
            .text()
            .await
            .expect_err("the body never arrived whole");
        server.join().expect("the little server");

        let error = ClientError::Http(error);
        assert!(format!("{error}").contains("error decoding response body"), "the operator's words: {error}");
        assert!(error.is_retryable(), "a body cut short is retried: {error}");
    }

    /// …and it really is retried until an answer arrives whole: the first response is cut short, the
    /// second is complete. The caller is told about the failure in between, exactly as for a socket
    /// that was never reached.
    #[tokio::test]
    async fn a_body_that_stops_mid_flight_is_retried_until_it_answers() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a listener");
        let addr = listener.local_addr().expect("the address");
        let server = std::thread::spawn(move || {
            use std::io::{Read, Write};
            let mut buf = [0u8; 4096];
            let (mut first, _) = listener.accept().expect("the first connection");
            let _ = first.read(&mut buf);
            let _ = first.write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: 100\r\nconnection: close\r\n\r\nhalf",
            );
            let _ = first.flush();
            drop(first);
            let (mut second, _) = listener.accept().expect("the second connection");
            let _ = second.read(&mut buf);
            let body = "data: [DONE]\n";
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = second.write_all(response.as_bytes());
            let _ = second.flush();
        });

        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let counter = std::sync::Arc::clone(&attempts);
        let log = std::sync::Arc::clone(&seen);
        let answer = retry_request(
            RetrySchedule::immediate(),
            move || {
                let attempts = std::sync::Arc::clone(&counter);
                async move {
                    attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let response = reqwest::Client::new()
                        .get(format!("http://{addr}/v1/models"))
                        .send()
                        .await
                        .map_err(ClientError::Http)?;
                    response.text().await.map_err(ClientError::Http)
                }
            },
            move |err, attempt, delay| log.lock().expect("log").push((err.to_string(), attempt, delay)),
        )
        .await
        .expect("the second attempt answers");
        server.join().expect("the little server");

        assert_eq!(answer, "data: [DONE]\n");
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2, "the cut-short body was tried again");
        let seen = seen.lock().expect("log");
        assert_eq!(seen.len(), 1, "the retried failure was reported to the caller");
        assert!(seen[0].0.contains("error decoding response body"), "{}", seen[0].0);
        assert_eq!(seen[0].1, 1);
    }

    /// A failure that can be fixed by trying again is tried again, and the caller is told each time.
    #[tokio::test]
    async fn a_retryable_failure_is_retried_until_it_is_answered() {
        let failures = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let counter = std::sync::Arc::clone(&failures);
        let log = std::sync::Arc::clone(&seen);

        let answer = retry_request(
            RetrySchedule::immediate(),
            move || {
                let attempt = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async move {
                    if attempt < 2 {
                        // The same words the operator saw: a request that could not be sent.
                        let err = reqwest::Client::new()
                            .post("http://127.0.0.1:1/v1/chat/completions")
                            .send()
                            .await
                            .expect_err("nothing listens on port 1");
                        Err(ClientError::Http(err))
                    } else {
                        Ok("answered")
                    }
                }
            },
            move |err, attempt, delay| {
                log.lock().expect("log").push((err.to_string(), attempt, delay));
            },
        )
        .await;

        assert_eq!(answer.expect("the third attempt is answered"), "answered");
        assert_eq!(failures.load(std::sync::atomic::Ordering::SeqCst), 3, "two failures, then the answer");
        let seen = seen.lock().expect("log");
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].1, 1, "the first failure is attempt 1");
        assert_eq!(seen[1].1, 2);
        assert!(seen[0].0.starts_with("http error:"), "{}", seen[0].0);
    }

    /// The **non-turn** wrapper retries too — the goal monitor's decision and compaction's summarizer
    /// call the provider through it, and neither has a stop to poll (see
    /// [`OpenAiClient::chat_completion_with_retrying`](crate::client::OpenAiClient::chat_completion_with_retrying)).
    #[tokio::test]
    async fn a_non_turn_caller_gets_the_same_retry() {
        use std::io::{Read, Write};
        // A server that dies on the first request and answers the second: exactly the provider that was
        // restarting, which is what the monitor used to give up on.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a listener");
        let addr = listener.local_addr().expect("the address");
        let server = std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            let (mut first, _) = listener.accept().expect("the first connection");
            let _ = first.read(&mut buf);
            drop(first);
            let (mut second, _) = listener.accept().expect("the second connection");
            let _ = second.read(&mut buf);
            let body = r#"{"id":"1","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"answered"},"finish_reason":"stop"}]}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = second.write_all(response.as_bytes());
        });

        let client = crate::client::OpenAiClient::new(format!("http://{addr}/v1"));
        let answer = client
            .chat_completion_with_retrying(
                &[crate::api::Message::user("hello")],
                None,
                None,
                "m",
                RetrySchedule::immediate(),
            )
            .await
            .expect("the second attempt is answered");
        assert_eq!(answer.choices[0].message.text().as_deref(), Some("answered"));
        server.join().expect("the little server");
    }

    /// An answer is not retried — the second attempt would send the same request and read the same
    /// answer, and a bad API key must fail in a second rather than in a minute.
    #[tokio::test]
    async fn an_answer_is_not_retried() {
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let counter = std::sync::Arc::clone(&attempts);
        let result: Result<(), ClientError> = retry_request(
            RetrySchedule::immediate(),
            move || {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async { Err(ClientError::AgentStatus(401, "invalid api key".to_string())) }
            },
            |_, _, _| panic!("a 401 is not retried"),
        )
        .await;
        assert!(matches!(result, Err(ClientError::AgentStatus(401, _))));
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1, "one attempt, and it is over");
    }

    /// The wait is **interruptible by dropping the future**, which is how the harness's Stop is felt
    /// during a one-minute interval rather than after it: the caller polls this inside its own
    /// `select!`.
    #[tokio::test]
    async fn a_stop_abandons_the_attempt_and_its_wait() {
        let started = std::time::Instant::now();
        // The real schedule: the wait after the first failure is five seconds, and a stop arrives
        // after 50ms.
        let outcome = tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(50)) => "stopped",
            _ = retry_request(
                RetrySchedule::default(),
                || async {
                    let err = reqwest::Client::new()
                        .post("http://127.0.0.1:1/v1/chat/completions")
                        .send()
                        .await
                        .expect_err("nothing listens on port 1");
                    Err::<(), ClientError>(ClientError::Http(err))
                },
                |_, _, _| {},
            ) => "answered",
        };
        assert_eq!(outcome, "stopped");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the five-second wait was abandoned when the caller dropped it (took {:?})",
            started.elapsed(),
        );
    }
}
