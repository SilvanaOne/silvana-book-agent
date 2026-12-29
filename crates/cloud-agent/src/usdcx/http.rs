//! The bridge's HTTP clients: HTTP/2 when the server offers it, and the Mozilla certificates built
//! into the program. reqwest's default is the machine's list, and a container may have none.

#![cfg_attr(
    not(test),
    allow(renamed_and_removed_lints),
    deny(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::unreachable,
        clippy::todo,
        clippy::unimplemented,
        clippy::indexing_slicing,
        clippy::string_slice,
        clippy::unchecked_duration_subtraction,
        clippy::arithmetic_side_effects,
        clippy::print_stdout,
        clippy::print_stderr,
        clippy::dbg_macro,
        clippy::disallowed_methods
    ),
    warn(renamed_and_removed_lints)
)]

use std::error::Error;
use std::sync::LazyLock;
use std::time::Duration;

// Needs 1.13.1: older versions can return a cut-off HTTP/2 answer as a complete one.
use hyper as _;
use reqwest::retry::for_host;
use reqwest::{Certificate, Client, ClientBuilder, Method};

/// Mozilla accepts this root for `.tr` names only, a limit that these certificates cannot carry.
const ONLY_FOR_TR: &[u8] = b"TUBITAK Kamu SM SSL Kok Sertifikasi";

static ROOTS: LazyLock<Vec<Certificate>> = LazyLock::new(|| {
    webpki_root_certs::TLS_SERVER_ROOT_CERTS
        .iter()
        .filter(|der| {
            !der.windows(ONLY_FOR_TR.len())
                .any(|part| part == ONLY_FOR_TR)
        })
        .filter_map(|der| Certificate::from_der(der).ok())
        .collect()
});

/// All requests to a server share one HTTP/2 connection, and a request that times out does not
/// close it: only an unanswered ping does, and the next request then gets a new connection.
const PING_EVERY: Duration = Duration::from_secs(5);
const PING_ANSWER_WITHIN: Duration = Duration::from_secs(5);
/// HTTP/2's default of 16 KB is far below what HTTP/1.1 takes.
const MAX_HEADERS: u32 = 256 * 1024;

/// Use it instead of `reqwest::Client::builder()`.
pub fn client_builder() -> ClientBuilder {
    with_pings(PING_EVERY, PING_ANSWER_WITHIN)
}

#[allow(clippy::disallowed_methods, reason = "the one place that builds this repository's client")]
fn with_pings(every: Duration, answer_within: Duration) -> ClientBuilder {
    Client::builder()
        .tls_certs_only(ROOTS.iter().cloned())
        .http2_keep_alive_interval(every)
        .http2_keep_alive_timeout(answer_within)
        .http2_keep_alive_while_idle(true)
        .http2_max_header_list_size(MAX_HEADERS)
        .retry(
            for_host(AnyHost)
                .no_budget()
                .classify_fn(|attempt| match *attempt.method() {
                    Method::GET | Method::HEAD if attempt.error().is_some_and(refused) => {
                        attempt.retryable()
                    }
                    _ => attempt.success(),
                }),
        )
}

/// reqwest ties a rule for repeated requests to a host; ours holds for every host.
struct AnyHost;

impl PartialEq<&str> for AnyHost {
    fn eq(&self, _: &&str) -> bool {
        true
    }
}

/// Whether an HTTP/2 server says that it did not process the request. reqwest would repeat any
/// such request by itself; ours repeat reads only, so that a payment is never sent twice.
fn refused(error: &(dyn Error + 'static)) -> bool {
    std::iter::successors(Some(error), |&error| error.source())
        .filter_map(|error| error.downcast_ref::<h2::Error>())
        .filter(|error| error.is_remote())
        .any(|error| {
            (error.is_go_away() && error.reason() == Some(h2::Reason::NO_ERROR))
                || (error.is_reset() && error.reason() == Some(h2::Reason::REFUSED_STREAM))
        })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    use super::*;

    #[test]
    fn the_built_in_roots_are_used() {
        let all = webpki_root_certs::TLS_SERVER_ROOT_CERTS.len();
        assert!(
            ROOTS.len() > 100 && ROOTS.len() + 1 >= all,
            "{}",
            ROOTS.len()
        );
        client_builder().build().unwrap();
    }

    /// What the HTTP/2 server of these tests does with a request.
    #[derive(Clone, Copy)]
    enum Reply {
        Ok,
        Refuse,
        /// No answer any more, to requests or pings; the connection stays open.
        Hang,
    }

    /// Serves one connection without TLS. `reply` gets the number of the request, from 0 on.
    async fn serve(mut stream: TcpStream, count: Arc<AtomicUsize>, reply: fn(usize) -> Reply) {
        let frame = |kind: u8, flags: u8, id: u32, body: &[u8]| {
            let mut frame = (body.len() as u32).to_be_bytes()[1..].to_vec();
            frame.extend([kind, flags]);
            frame.extend(id.to_be_bytes());
            frame.extend(body);
            frame
        };
        let mut preface = [0; 24];
        stream.read_exact(&mut preface).await.unwrap();
        stream.write_all(&frame(4, 0, 0, &[])).await.unwrap();
        loop {
            let mut head = [0; 9];
            if stream.read_exact(&mut head).await.is_err() {
                return;
            }
            let [a, b, c, kind, flags, id @ ..] = head;
            let mut body = vec![0; u32::from_be_bytes([0, a, b, c]) as usize];
            stream.read_exact(&mut body).await.unwrap();
            let id = u32::from_be_bytes(id);
            let last = flags & 1 == 1;
            let answer = match (kind, last) {
                (4, false) => frame(4, 1, 0, &[]),
                (6, false) => frame(6, 1, 0, &body),
                (0 | 1, true) => match reply(count.fetch_add(1, Ordering::SeqCst)) {
                    // HEADERS with `:status: 200`, then RST_STREAM with REFUSED_STREAM.
                    Reply::Ok => frame(1, 5, id, &[0x88]),
                    Reply::Refuse => frame(3, 0, id, &7u32.to_be_bytes()),
                    Reply::Hang => std::future::pending().await,
                },
                _ => continue,
            };
            stream.write_all(&answer).await.unwrap();
        }
    }

    /// The server's address and the number of requests it got.
    async fn server(reply: fn(usize) -> Reply) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let count = Arc::new(AtomicUsize::new(0));
        let counter = count.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(serve(stream, counter.clone(), reply));
            }
        });
        (url, count)
    }

    fn client(builder: ClientBuilder) -> Client {
        builder.no_proxy().http2_prior_knowledge().build().unwrap()
    }

    #[tokio::test]
    async fn a_connection_that_hangs_is_replaced() {
        let (url, count) = server(|n| if n == 1 { Reply::Hang } else { Reply::Ok }).await;
        let ping = Duration::from_millis(300);
        let client = client(with_pings(ping, ping).timeout(Duration::from_secs(20)));
        client.get(&url).send().await.unwrap();
        let error = client.get(&url).send().await.unwrap_err();
        assert!(error.is_timeout(), "{error:?}");
        client.get(&url).send().await.unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn only_a_read_is_repeated() {
        let first_refused = |n| if n == 0 { Reply::Refuse } else { Reply::Ok };
        let (url, count) = server(first_refused).await;
        client(client_builder()).get(&url).send().await.unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 2);
        let (url, count) = server(first_refused).await;
        let payment = client(client_builder()).post(&url).body("pay").send().await;
        assert!(payment.is_err());
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }
}
