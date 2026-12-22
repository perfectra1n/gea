//! The stall timeout (`http_timeout`): how long a request may go without moving in either
//! direction.
//!
//! Not `reqwest::ClientBuilder::read_timeout`, although it sounds like it: that clock starts with
//! the request and runs until the response head, a body being sent included, so a large upload
//! over a slow line was cut off in the middle, moving all the while. Here every piece of the body
//! the connection takes starts the clock again, and so does the end of it, from which the server
//! has the whole time for its answer. The end of a body of a known length is when that many bytes
//! went, since the connection never asks for more. The clock runs from the last piece the
//! connection took, whatever the body's own source is doing: hyper says nothing of what it has
//! flushed, so a source slower than the limit (a program writing to gea's standard input that
//! pauses longer) is a stall too. The answer's body is timed from when each piece of it is asked
//! for ([`body`]), so a slow reader of it (a pager) is no stall. Opening the connection is not
//! counted either: until it is open nothing has been sent, and `connect_timeout` bounds it
//! ([`watch_connects`]).
//!
//! What the connection has taken may still be on its way. The operating system buffers it, up to a
//! few megabytes on a fast line, and takes more only once a good part of that is out, so a limit
//! of a few seconds can still be too short for a very slow one.

use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, ready};
use std::time::Duration;

use bytes::Bytes;
use futures::StreamExt as _;
use http_body::{Body, Frame, SizeHint};
use tokio::time::Instant;

use super::transport::ByteStream;
use crate::error::{Error, ErrorKind, Phase};

/// The most of a body handed over at once: a body in memory is one large piece, whose sending
/// would otherwise count as a single step.
const PIECE: usize = 16 * 1024;

/// What a request is doing, and since when nothing has moved.
#[derive(Clone)]
struct Clock(Arc<Mutex<State>>);

#[derive(Clone, Copy)]
struct State {
    /// When something last moved.
    since: Option<Instant>,
    /// Still sending the body.
    sending: bool,
    /// A connection is being opened for it (TCP and TLS), which `connect_timeout` bounds:
    /// nothing is sent yet, so no stall is counted. See [`watch_connects`].
    connecting: bool,
}

/// How long a connection being opened pauses the clock at most: the transports'
/// `connect_timeout`. Past it the request went out over another connection (one from the pool
/// won the race, and the new one goes on in the background), and the clock runs.
const CONNECT_LIMIT: Duration = Duration::from_secs(10);

impl Clock {
    /// Something moved: a piece of the body was taken, which also means a connection is up.
    fn set(&self, since: Option<Instant>, sending: bool) {
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        (state.since, state.sending, state.connecting) = (since, sending, false);
    }

    /// A connection began to be opened (`true`), or is open or failed (`false`), from when
    /// the clock runs again.
    ///
    /// A connect that ends once the request is no longer waiting on it (it went out over a
    /// connection from the pool, and has moved since) changes nothing.
    fn connecting(&self, on: bool) {
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if on {
            state.connecting = true;
        } else if state.connecting {
            state.connecting = false;
            state.since = Some(Instant::now());
        }
    }

    /// Whether `self` and `other` are one request's clock.
    fn same(&self, other: &Clock) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    fn get(&self) -> State {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// `request`, sent with `client`: `Err` with the phase it was in once nothing has moved for
/// `limit`.
pub(super) async fn execute(
    client: &reqwest::Client,
    mut request: reqwest::Request,
    limit: Duration,
) -> Result<reqwest::Result<reqwest::Response>, Phase> {
    let clock = Clock(Arc::new(Mutex::new(State {
        since: Some(Instant::now()),
        sending: false,
        connecting: false,
    })));
    let left = request
        .headers()
        .get(http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok()?.parse::<u64>().ok());
    if let Some(body) = request.body_mut() {
        // A small body in memory is sent in one step, and stays one reqwest can send again over a
        // connection that turned out to be closed.
        if body.as_bytes().is_none_or(|b| b.len() > PIECE) {
            clock.set(Some(Instant::now()), true);
            let inner = std::mem::take(body);
            *body = reqwest::Body::wrap(Watched {
                inner,
                rest: Bytes::new(),
                left,
                clock: clock.clone(),
            });
        }
    }
    let started = Instant::now();
    // Polled in this task, so the connector sees the clock ([`watch_connects`]).
    let answer = WATCHING.scope(clock.clone(), client.execute(request));
    tokio::pin!(answer);
    loop {
        let state = clock.get();
        let since = state.since.unwrap_or_else(Instant::now);
        let connecting = state.connecting && started.elapsed() < CONNECT_LIMIT;
        let due = match connecting {
            true => Instant::now() + limit,
            false => since + limit,
        };
        tokio::select! {
            biased;
            answer = &mut answer => return Ok(answer),
            () = tokio::time::sleep_until(due) => {
                let now = clock.get();
                let connecting = now.connecting && started.elapsed() < CONNECT_LIMIT;
                if !connecting && now.since.is_some_and(|since| since.elapsed() >= limit) {
                    return Err(if now.sending { Phase::Send } else { Phase::Headers });
                }
            }
        }
    }
}

tokio::task_local! {
    /// The clock of the request being sent in this task, for the connector to say when it opens a
    /// connection for it.
    static WATCHING: Clock;
}

/// `b` with its connector telling the stall clock of the request it opens a connection for
/// when it begins and ends: the time a TCP connect or a TLS handshake takes is no stall, as
/// nothing has been sent, and `connect_timeout` bounds it. A request sent over a connection
/// already open is timed from its start.
pub(crate) fn watch_connects(b: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
    b.connector_layer(ConnectWatch)
}

#[derive(Clone)]
struct ConnectWatch;

impl<S> tower_layer::Layer<S> for ConnectWatch {
    type Service = Watching<S>;

    fn layer(&self, inner: S) -> Watching<S> {
        Watching(inner)
    }
}

#[derive(Clone)]
struct Watching<S>(S);

/// A connect, telling the clock of the request that waits on it when it ends, is dropped
/// (`connect_timeout` drops it), or is left to the background: hyper hands a connect that lost
/// the race with a pooled connection to its executor, which polls it outside the request's task,
/// where the request no longer waits on it.
struct Connect<F> {
    connect: Pin<Box<F>>,
    /// Until the request stops waiting on it.
    clock: Option<Clock>,
}

impl<F> Connect<F> {
    fn release(&mut self) {
        if let Some(clock) = self.clock.take() {
            clock.connecting(false);
        }
    }
}

impl<F: std::future::Future> std::future::Future for Connect<F> {
    type Output = F::Output;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<F::Output> {
        let this = &mut *self;
        if let Some(clock) = &this.clock {
            let waited_on = WATCHING.try_with(|c| c.same(clock)).unwrap_or(false);
            if !waited_on {
                this.release();
            }
        }
        let out = ready!(this.connect.as_mut().poll(cx));
        this.release();
        Poll::Ready(out)
    }
}

impl<F> Drop for Connect<F> {
    fn drop(&mut self) {
        self.release();
    }
}

/// What a connector answers, boxed.
type Connecting<T, E> =
    Pin<Box<dyn std::future::Future<Output = std::result::Result<T, E>> + Send>>;

impl<S, R> tower_service::Service<R> for Watching<S>
where
    S: tower_service::Service<R>,
    S::Future: Send + 'static,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = Connecting<S::Response, S::Error>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<std::result::Result<(), Self::Error>> {
        self.0.poll_ready(cx)
    }

    fn call(&mut self, dst: R) -> Self::Future {
        // Outside a request's task (a connection opened ahead of one) there is no clock.
        let clock = WATCHING.try_with(Clock::clone).ok();
        if let Some(clock) = &clock {
            clock.connecting(true);
        }
        Box::pin(Connect { connect: Box::pin(self.0.call(dst)), clock })
    }
}

/// A body that says when the connection takes a piece of it.
struct Watched {
    inner: reqwest::Body,
    /// What is left of the piece `inner` gave last.
    rest: Bytes,
    /// How many bytes are still to go, when the request says how long its body is.
    left: Option<u64>,
    clock: Clock,
}

impl Body for Watched {
    type Data = Bytes;
    type Error = reqwest::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, reqwest::Error>>> {
        if self.rest.is_empty() {
            // Pending leaves the clock as it is: it runs from the last piece taken.
            match ready!(Pin::new(&mut self.inner).poll_frame(cx)) {
                Some(Ok(frame)) => match frame.into_data() {
                    Ok(data) => self.rest = data,
                    Err(trailers) => {
                        self.clock.set(Some(Instant::now()), false);
                        return Poll::Ready(Some(Ok(trailers)));
                    }
                },
                other => {
                    self.clock.set(Some(Instant::now()), false);
                    return Poll::Ready(other);
                }
            }
        }
        let take = self.rest.len().min(PIECE);
        let piece = self.rest.split_to(take);
        if let Some(left) = &mut self.left {
            *left = left.saturating_sub(take as u64);
        }
        // The end may never be asked for once every byte is out.
        let sending = !self.is_end_stream() && self.left != Some(0);
        self.clock.set(Some(Instant::now()), sending);
        Poll::Ready(Some(Ok(Frame::data(piece))))
    }

    fn is_end_stream(&self) -> bool {
        self.rest.is_empty()
            && (self.inner.is_end_stream() || self.inner.size_hint().exact() == Some(0))
    }

    fn size_hint(&self) -> SizeHint {
        let rest = self.rest.len() as u64;
        let inner = self.inner.size_hint();
        let mut hint = SizeHint::new();
        hint.set_lower(inner.lower().saturating_add(rest));
        if let Some(upper) = inner.upper().and_then(|u| u.checked_add(rest)) {
            hint.set_upper(upper);
        }
        hint
    }
}

/// Nothing moved for `limit`, the stall timeout, while `phase`.
pub(super) fn stalled(host: &str, limit: Duration, phase: Phase) -> Error {
    Error::new(ErrorKind::Timeout { host: host.to_owned(), after: limit, phase })
}

/// `chunks`, an answer's body from `host`, ending in an error once the next piece of it has been
/// asked for and nothing came for `limit`.
pub(super) fn body(chunks: ByteStream, host: String, limit: Duration) -> ByteStream {
    futures::stream::unfold(Some(chunks), move |chunks| {
        let host = host.clone();
        async move {
            let mut chunks = chunks?;
            match tokio::time::timeout(limit, chunks.next()).await {
                Ok(chunk) => Some((chunk?, Some(chunks))),
                Err(_) => Some((Err(stalled(&host, limit, Phase::Body)), None)),
            }
        }
    })
    .boxed()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A server on a fresh port that reads `body` bytes of a request (`None`: none at all) and
    /// then never answers.
    async fn silent(body: Option<usize>) -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        tokio::spawn(async move {
            loop {
                let Ok((mut tcp, _)) = listener.accept().await else { return };
                tokio::spawn(async move {
                    if let Some(body) = body {
                        let mut buf = vec![0u8; 64 * 1024];
                        let mut read = 0;
                        // The head, then the body: counted together, generously.
                        while read < body {
                            let Ok(n @ 1..) = tcp.read(&mut buf).await else { return };
                            read += n;
                        }
                    }
                    std::future::pending::<()>().await;
                    let _ = tcp.write_all(b"").await;
                });
            }
        });
        port
    }

    /// Bug this prevents: a slow TLS handshake (or TCP connect) taken for a stall after the
    /// request was sent, so a write said it may have been done (and `auth login --create-token`
    /// that a token may exist) when nothing had reached the server. The connect has its own
    /// limit, and the stall clock starts once the connection is up.
    #[tokio::test]
    async fn a_slow_handshake_is_no_stall() {
        // Takes the TCP connection and never answers the TLS hello.
        let port = silent(None).await;
        let client = watch_connects(reqwest::Client::builder())
            .connect_timeout(Duration::from_millis(1200))
            .build()
            .expect("client");
        let request = client
            .post(format!("https://127.0.0.1:{port}/x"))
            .body(reqwest::Body::wrap_stream(chunks(4, 4096)))
            .build()
            .expect("request");
        let limit = Duration::from_millis(300);
        let got = tokio::time::timeout(Duration::from_secs(10), execute(&client, request, limit))
            .await
            .expect("ends");
        match got {
            Ok(Err(e)) => assert!(e.is_connect() || e.is_timeout(), "{e:?}"),
            other => panic!("the connect's own failure, not a stall: {other:?}"),
        }
    }

    fn clock_connecting() -> Clock {
        Clock(Arc::new(Mutex::new(State {
            since: Some(Instant::now()),
            sending: true,
            connecting: true,
        })))
    }

    /// Bug this prevents: the stall clock left paused when a connection from the pool won the
    /// race with one being opened, which then went on in the background. Taking a piece of the
    /// body means a connection is up.
    #[test]
    fn a_body_taken_means_a_connection_is_up() {
        let clock = clock_connecting();
        let mut body = Watched {
            inner: reqwest::Body::from(vec![b'x'; 10]),
            rest: Bytes::new(),
            left: None,
            clock: clock.clone(),
        };
        let mut cx = Context::from_waker(std::task::Waker::noop());
        let frame = Pin::new(&mut body).poll_frame(&mut cx);
        assert!(matches!(frame, Poll::Ready(Some(Ok(_)))));
        assert!(!clock.get().connecting);
    }

    /// Bug this prevents: a connect given up on (`connect_timeout`, which drops it) leaving the
    /// clock paused for good.
    #[tokio::test]
    async fn a_connect_given_up_on_unpauses_the_clock() {
        #[derive(Clone)]
        struct Never;
        impl tower_service::Service<()> for Never {
            type Response = ();
            type Error = ();
            type Future = std::future::Pending<std::result::Result<(), ()>>;
            fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<std::result::Result<(), ()>> {
                Poll::Ready(Ok(()))
            }
            fn call(&mut self, (): ()) -> Self::Future {
                std::future::pending()
            }
        }
        let clock = Clock(Arc::new(Mutex::new(State {
            since: Some(Instant::now()),
            sending: false,
            connecting: false,
        })));
        let connect = WATCHING
            .sync_scope(clock.clone(), || tower_service::Service::call(&mut Watching(Never), ()));
        assert!(clock.get().connecting);
        drop(connect);
        assert!(!clock.get().connecting);
    }

    /// Bug this prevents: a request already on a pooled connection paused, or its clock reset,
    /// by a connect that lost the race and went on in the background. Once a request has
    /// moved, a connect ending says nothing of it.
    #[test]
    fn a_connect_ending_after_the_request_moved_changes_nothing() {
        let clock = clock_connecting();
        let moved = Instant::now();
        clock.set(Some(moved), true);
        std::thread::sleep(Duration::from_millis(5));
        clock.connecting(false);
        assert_eq!(clock.get().since, Some(moved), "not reset");
    }

    /// A connect that the request stopped waiting for (a pooled connection won, and the connect
    /// was handed to the background) stops pausing its clock as soon as it is polled elsewhere.
    #[tokio::test]
    async fn a_connect_left_to_the_background_lets_the_clock_run() {
        #[derive(Clone)]
        struct Never;
        impl tower_service::Service<()> for Never {
            type Response = ();
            type Error = ();
            type Future = std::future::Pending<std::result::Result<(), ()>>;
            fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<std::result::Result<(), ()>> {
                Poll::Ready(Ok(()))
            }
            fn call(&mut self, (): ()) -> Self::Future {
                std::future::pending()
            }
        }
        let clock = Clock(Arc::new(Mutex::new(State {
            since: Some(Instant::now()),
            sending: false,
            connecting: false,
        })));
        let mut connect = WATCHING
            .sync_scope(clock.clone(), || tower_service::Service::call(&mut Watching(Never), ()));
        let mut cx = Context::from_waker(std::task::Waker::noop());
        // Waited on by the request: it pauses the clock.
        let _ = WATCHING.sync_scope(clock.clone(), || connect.as_mut().poll(&mut cx));
        assert!(clock.get().connecting);
        // Polled in another task: the request has gone on without it.
        let _ = connect.as_mut().poll(&mut cx);
        assert!(!clock.get().connecting);
    }

    fn chunks(n: usize, size: usize) -> impl futures::Stream<Item = std::io::Result<Bytes>> {
        futures::stream::iter((0..n).map(move |_| Ok(Bytes::from(vec![b'x'; size]))))
    }

    /// Bug this prevents: a streamed body of a known length, all of it sent, still counted as
    /// being sent, since hyper never asks for the end of it: a server silent after the whole
    /// body was reported as a stall while sending.
    #[tokio::test]
    async fn a_whole_body_of_a_known_length_is_sent() {
        const SIZE: usize = 256 * 1024;
        let port = silent(Some(SIZE)).await;
        let client = reqwest::Client::new();
        let request = client
            .post(format!("http://127.0.0.1:{port}/x"))
            .header(http::header::CONTENT_LENGTH, SIZE)
            .body(reqwest::Body::wrap_stream(chunks(SIZE / 4096, 4096)))
            .build()
            .expect("request");
        let limit = Duration::from_millis(300);
        let got = tokio::time::timeout(limit * 20, execute(&client, request, limit)).await;
        assert!(matches!(got, Ok(Err(Phase::Headers))), "{got:?}");
    }

    /// Bug this prevents: a stalled server never noticed while the body's source was slow, as
    /// the clock stood still whenever the source had nothing to give. It runs from the last
    /// piece the connection took.
    #[tokio::test]
    async fn a_stall_behind_a_slow_source_is_noticed() {
        let port = silent(None).await;
        let client = reqwest::Client::new();
        let first = futures::stream::iter([Ok::<_, std::io::Error>(Bytes::from_static(b"x"))]);
        let body = first.chain(futures::stream::pending());
        let request = client
            .post(format!("http://127.0.0.1:{port}/x"))
            .body(reqwest::Body::wrap_stream(body))
            .build()
            .expect("request");
        let limit = Duration::from_millis(300);
        let got = tokio::time::timeout(limit * 20, execute(&client, request, limit)).await;
        assert!(matches!(got, Ok(Err(Phase::Send))), "{got:?}");
    }
}
