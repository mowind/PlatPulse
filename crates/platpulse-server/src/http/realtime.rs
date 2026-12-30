//! Compact, bounded Server-Sent Event invalidation hubs.
//!
//! REST remains authoritative: this module only records a bounded sequence of
//! invalidations and reset notifications. Public and Admin routers own
//! separate hubs, so an administrative event can never cross the Public
//! projection boundary.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::response::sse::Event;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};
use tokio_stream::Stream;
use utoipa::ToSchema;

const EVENT_VERSION: u64 = 1;
const DEFAULT_BUFFER_CAPACITY: usize = 256;
pub(crate) const DEFAULT_MAX_SSE_CONNECTIONS: usize = 256;
const AUTH_CHECK_INTERVAL: Duration = Duration::from_secs(1);
const HOLD_BACKOFF_INITIAL: Duration = Duration::from_secs(1);
const HOLD_BACKOFF_MAX: Duration = Duration::from_secs(5);

/// A resource the Public stream can invalidate. Each names a set of Home
/// queries the browser refetches; the Public hub cannot carry anything else.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PublicResource {
    Node,
    Network,
    Validator,
    Geo,
    RewardWallet,
    /// Every Public projection, such as after a retention policy change.
    Collection,
}

/// A resource the Admin stream can invalidate. Each names a set of Admin
/// queries the browser refetches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AdminResource {
    Node,
    Peer,
    Agent,
    Geo,
    Network,
    Validator,
    Access,
    Alerts,
    Notifications,
    Operations,
    Retention,
    Backups,
    Doctor,
}

/// Why a reset event (`reset: true`) tells the browser its cached state can
/// no longer be patched by single invalidations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ResetReason {
    /// The cursor missed events (buffer overflow, earlier Server process),
    /// or a Node Purge or Agent removal took rows away.
    Collection,
    /// The Site Access Mode changed.
    SiteAccessMode,
    /// The Server is stopping; the stream closes after this event. Only
    /// [`RealtimeHub::shutdown`] publishes it.
    ServerShutdown,
}

/// The closed vocabulary of one hub. Implemented only by [`PublicResource`]
/// and [`AdminResource`], so a hub cannot carry the other surface's names.
pub(crate) trait RealtimeResource:
    std::fmt::Debug + Copy + Eq + Serialize + ToSchema + Send + Sync + 'static
{
    /// OpenAPI schema of [`Invalidation::resource`]: a reference to this
    /// vocabulary or to [`ResetReason`]. Derived generics would inline the
    /// vocabulary, and the browser client needs it as its own named type.
    fn event_resource_schema() -> utoipa::openapi::RefOr<utoipa::openapi::schema::Schema> {
        utoipa::openapi::schema::OneOfBuilder::new()
            .item(utoipa::openapi::Ref::from_schema_name(Self::name()))
            .item(utoipa::openapi::Ref::from_schema_name(ResetReason::name()))
            .description(Some(
                "The resource to refetch, or the reset reason when `reset` is true.",
            ))
            .into()
    }
}

impl RealtimeResource for PublicResource {}
impl RealtimeResource for AdminResource {}

/// The `resource` field of an Invalidation Event: the hub's own resource for
/// an invalidation, the reset reason for a reset. Both serialize as the bare
/// snake_case name, so the wire carries one string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub(crate) enum EventResource<R> {
    Resource(R),
    Reset(ResetReason),
}

/// One Invalidation Event (webui.md §6.3). REST stays authoritative: the event
/// only names what to refetch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Invalidation<R: RealtimeResource> {
    pub version: u64,
    /// The cursor a reconnect sends back as `Last-Event-ID`.
    pub event_id: u64,
    #[schema(schema_with = R::event_resource_schema)]
    pub resource: EventResource<R>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resource_id: Option<String>,
    /// Always equal to `eventId`: the hub sequence is the one monotonic
    /// revision of a stream.
    pub revision: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reset: Option<bool>,
}

impl<R: RealtimeResource> Invalidation<R> {
    fn reset(event_id: u64, reason: ResetReason) -> Self {
        Self {
            version: EVENT_VERSION,
            event_id,
            resource: EventResource::Reset(reason),
            resource_id: None,
            revision: event_id,
            reset: Some(true),
        }
    }

    /// The last event a stream sends before it closes.
    fn closes_stream(&self) -> bool {
        self.resource == EventResource::Reset(ResetReason::ServerShutdown)
    }
}

#[cfg(test)]
impl<R: RealtimeResource> Invalidation<R> {
    /// The `resource` string this event carries on the wire.
    pub(crate) fn wire_resource(&self) -> String {
        match serde_json::to_value(self.resource) {
            Ok(serde_json::Value::String(name)) => name,
            other => panic!("a realtime resource serializes as a string, got {other:?}"),
        }
    }
}

#[derive(Debug, Clone)]
struct StoredEvent<R: RealtimeResource> {
    event: Invalidation<R>,
}

#[derive(Debug)]
struct HubState<R: RealtimeResource> {
    next_id: u64,
    events: VecDeque<StoredEvent<R>>,
    /// Highest event ID this hub can no longer replay: removed because the
    /// bounded buffer overflowed, or issued by an earlier Server process
    /// before this hub's sequence started. Coalescing may create ID gaps
    /// without losing replay coverage.
    dropped_through: u64,
    closed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ConnectionLimitReached;

/// Server-wide cap on concurrent SSE streams shared across the Public and
/// Admin hubs.
#[derive(Clone, Debug)]
pub(crate) struct SseConnectionLimit {
    permits: Arc<Semaphore>,
}

impl SseConnectionLimit {
    pub(crate) fn new(max_connections: usize) -> Self {
        assert!(max_connections > 0, "SSE connection limit must be positive");
        Self {
            permits: Arc::new(Semaphore::new(max_connections)),
        }
    }

    fn try_acquire(&self) -> Result<OwnedSemaphorePermit, ConnectionLimitReached> {
        Arc::clone(&self.permits)
            .try_acquire_owned()
            .map_err(|_| ConnectionLimitReached)
    }
}

impl Default for SseConnectionLimit {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_SSE_CONNECTIONS)
    }
}

#[derive(Debug)]
struct HubInner<R: RealtimeResource> {
    capacity: usize,
    state: Mutex<HubState<R>>,
    notify: Notify,
    shutdown_notify: Notify,
    closed: AtomicBool,
    connections: AtomicU64,
    connection_limit: SseConnectionLimit,
}

/// A bounded invalidation stream over one surface's resources. Cloning it
/// shares the sequence and buffer.
#[derive(Clone, Debug)]
pub(crate) struct RealtimeHub<R: RealtimeResource> {
    inner: Arc<HubInner<R>>,
}

struct ConnectionGuard<R: RealtimeResource> {
    inner: Arc<HubInner<R>>,
    permit: Option<OwnedSemaphorePermit>,
}

impl<R: RealtimeResource> Drop for ConnectionGuard<R> {
    fn drop(&mut self) {
        // Release the global permit before decrementing `connections` so any
        // observer that sees `active_connections() == 0` can immediately open
        // a replacement stream.
        drop(self.permit.take());
        self.inner.connections.fetch_sub(1, Ordering::AcqRel);
    }
}

impl<R: RealtimeResource> Default for RealtimeHub<R> {
    /// The serving hub. Its sequence starts at the wall clock so every ID it
    /// issues is above any ID an earlier process issued: the buffer is in
    /// memory, and an open tab reconnecting with a cursor from before a
    /// restart must be told to reset instead of waiting in silence until the
    /// new sequence climbs past it.
    fn default() -> Self {
        Self::with_connection_limit(SseConnectionLimit::default())
    }
}

/// Microseconds since the Unix epoch. A process cannot issue one event per
/// microsecond of its lifetime, so the next process starts above the last ID
/// of the previous one, and the value stays a safe JavaScript integer until
/// the year 2255.
fn process_sequence_start() -> u64 {
    u64::try_from(OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000).unwrap_or(0)
}

/// What a bound stream may do after re-checking its authorization.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamAuth {
    /// Authorization is current: send this stream's events.
    Open,
    /// The Server could not read authorization state: keep the connection open,
    /// send nothing, and retry with backoff without advancing the cursor.
    Hold,
    /// Authorization ended — session revoked/expired/disabled/role changed, or
    /// anonymous Home switched to Private.
    Close,
}

enum StreamAuthSource {
    Session {
        session_id: String,
        connected_role: String,
        session_expires_at: OffsetDateTime,
    },
    Guest,
}

impl StreamAuthSource {
    fn expiry(&self) -> Option<OffsetDateTime> {
        match self {
            Self::Session {
                session_expires_at, ..
            } => Some(*session_expires_at),
            Self::Guest => None,
        }
    }

    async fn check(&self, db: &crate::database::ServerDatabase) -> StreamAuth {
        match self {
            Self::Session {
                session_id,
                connected_role,
                session_expires_at,
            } => bound_session(db, session_id, connected_role, *session_expires_at).await,
            Self::Guest => bound_guest(db).await,
        }
    }
}

enum AuthStep {
    Open,
    Hold,
    Exit,
}

/// Re-check a bound stream's Session against the database plus the absolute
/// lifetime the Server verified when the stream was opened.
///
/// The lifetime is local on purpose: an unreadable database must not extend a
/// Session past `session_expires_at`, and holding a stream is not an
/// authorization.
async fn bound_session(
    db: &crate::database::ServerDatabase,
    session_id: &str,
    connected_role: &str,
    session_expires_at: OffsetDateTime,
) -> StreamAuth {
    if crate::auth::now_utc() > session_expires_at {
        return StreamAuth::Close;
    }
    match crate::auth::session_state(db, session_id, Some(connected_role)).await {
        crate::auth::SessionState::Current => StreamAuth::Open,
        crate::auth::SessionState::Ended => StreamAuth::Close,
        crate::auth::SessionState::Unknown => StreamAuth::Hold,
    }
}

/// Re-check whether anonymous Home remains enabled for a Guest stream. A
/// database read failure holds the stream open rather than mistaking an outage
/// for Private mode. Concurrent checks within `AUTH_CHECK_INTERVAL` share one
/// database query via [`crate::database::ServerDatabase::check_guest_open_coalesced`].
async fn bound_guest(db: &crate::database::ServerDatabase) -> StreamAuth {
    match db.check_guest_open_coalesced(AUTH_CHECK_INTERVAL).await {
        Ok(true) => StreamAuth::Open,
        Ok(false) => StreamAuth::Close,
        Err(error) => {
            tracing::warn!(
                error = %error,
                "guest access recheck could not read the database; the stream stays open"
            );
            StreamAuth::Hold
        }
    }
}

async fn send_shutdown_event<R: RealtimeResource>(
    hub: &RealtimeHub<R>,
    sender: &tokio::sync::mpsc::Sender<Result<Event, Infallible>>,
    cursor: &mut u64,
) {
    if let Some(event) = hub.shutdown_event(cursor) {
        let _ = sender
            .send(RealtimeHub::<R>::format_invalidation(&event))
            .await;
    }
}

async fn check_auth_or_exit<R: RealtimeResource>(
    hub: &RealtimeHub<R>,
    sender: &tokio::sync::mpsc::Sender<Result<Event, Infallible>>,
    cursor: &mut u64,
    db: &crate::database::ServerDatabase,
    source: &StreamAuthSource,
) -> AuthStep {
    let auth = tokio::select! {
        biased;
        _ = sender.closed() => return AuthStep::Exit,
        _ = hub.wait_closed() => {
            send_shutdown_event(hub, sender, cursor).await;
            return AuthStep::Exit;
        }
        auth = source.check(db) => auth,
    };
    match auth {
        StreamAuth::Open => AuthStep::Open,
        StreamAuth::Hold => AuthStep::Hold,
        StreamAuth::Close => {
            let _ = sender.send(RealtimeHub::<R>::reset_event()).await;
            AuthStep::Exit
        }
    }
}

impl<R: RealtimeResource> RealtimeHub<R> {
    pub(crate) fn with_connection_limit(connection_limit: SseConnectionLimit) -> Self {
        Self::starting_at(
            DEFAULT_BUFFER_CAPACITY,
            process_sequence_start(),
            connection_limit,
        )
    }

    #[cfg(test)]
    pub(crate) fn new(capacity: usize) -> Self {
        Self::new_with_limit(capacity, SseConnectionLimit::default())
    }

    #[cfg(test)]
    pub(crate) fn new_with_limit(capacity: usize, connection_limit: SseConnectionLimit) -> Self {
        Self::starting_at(capacity, 0, connection_limit)
    }

    /// A hub whose first event ID is `start + 1`. Every cursor below `start`
    /// belongs to an earlier sequence and is answered with a reset.
    fn starting_at(capacity: usize, start: u64, connection_limit: SseConnectionLimit) -> Self {
        assert!(capacity > 0, "SSE buffer capacity must be positive");
        Self {
            inner: Arc::new(HubInner {
                capacity,
                state: Mutex::new(HubState {
                    next_id: start,
                    events: VecDeque::new(),
                    dropped_through: start,
                    closed: false,
                }),
                notify: Notify::new(),
                shutdown_notify: Notify::new(),
                closed: AtomicBool::new(false),
                connections: AtomicU64::new(0),
                connection_limit,
            }),
        }
    }

    pub(crate) fn active_connections(&self) -> u64 {
        self.inner.connections.load(Ordering::Acquire)
    }

    pub(crate) fn buffered_event_count(&self) -> u64 {
        self.inner
            .state
            .lock()
            .expect("SSE hub mutex poisoned")
            .events
            .len() as u64
    }

    /// Return the hub cursor at one instant. REST handlers capture this
    /// before querying their authoritative projection and return it to the
    /// browser so the first SSE connection can replay anything published
    /// during that query.
    pub(crate) fn current_id(&self) -> u64 {
        self.inner
            .state
            .lock()
            .expect("SSE hub mutex poisoned")
            .next_id
    }

    fn try_connection_guard(&self) -> Result<ConnectionGuard<R>, ConnectionLimitReached> {
        let permit = self.inner.connection_limit.try_acquire()?;
        self.inner.connections.fetch_add(1, Ordering::AcqRel);
        Ok(ConnectionGuard {
            inner: Arc::clone(&self.inner),
            permit: Some(permit),
        })
    }

    fn is_closed(&self) -> bool {
        self.inner.closed.load(Ordering::Acquire)
    }

    async fn wait_closed(&self) {
        let notified = self.inner.shutdown_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.is_closed() {
            return;
        }
        notified.await;
    }

    fn has_pending_after(&self, cursor: u64) -> bool {
        let state = self.inner.state.lock().expect("SSE hub mutex poisoned");
        cursor < state.dropped_through
            || state
                .events
                .iter()
                .any(|stored| stored.event.event_id > cursor)
    }

    fn shutdown_event(&self, cursor: &mut u64) -> Option<Invalidation<R>> {
        let state = self.inner.state.lock().expect("SSE hub mutex poisoned");
        if !state.closed {
            return None;
        }
        let event = state
            .events
            .iter()
            .rev()
            .find(|stored| stored.event.closes_stream() && stored.event.event_id > *cursor)
            .map(|stored| stored.event.clone())?;
        *cursor = event.event_id;
        Some(event)
    }

    fn format_invalidation(invalidation: &Invalidation<R>) -> Result<Event, Infallible> {
        let id = invalidation.event_id.to_string();
        let data = serde_json::to_string(invalidation).expect("invalidation serializes");
        Ok(Event::default().id(id).event("invalidation").data(data))
    }

    /// A newly opened stream has already fetched its authoritative REST
    /// state, so it must not replay stale buffered invalidations. Only an
    /// explicit Last-Event-ID asks for replay after a reconnect.
    fn initial_cursor(&self, last_event_id: Option<u64>) -> u64 {
        last_event_id.unwrap_or_else(|| {
            self.inner
                .state
                .lock()
                .expect("SSE hub mutex poisoned")
                .next_id
        })
    }

    /// Publish an invalidation, coalescing the most recent event for the same
    /// `(resource, resource_id)` key. `resource_id = None` invalidates every
    /// item of the resource. Returns the event ID, which is also its revision.
    pub(crate) fn publish(&self, resource: R, resource_id: Option<impl Into<String>>) -> u64 {
        self.publish_inner(
            EventResource::Resource(resource),
            resource_id.map(Into::into),
            false,
        )
    }

    /// Publish a reset. It never carries a private Node ID.
    pub(crate) fn publish_reset(&self, reason: ResetReason) -> u64 {
        self.publish_inner(EventResource::Reset(reason), None, true)
    }

    fn publish_inner(
        &self,
        resource: EventResource<R>,
        resource_id: Option<String>,
        reset: bool,
    ) -> u64 {
        let mut state = self.inner.state.lock().expect("SSE hub mutex poisoned");
        if state.closed {
            return state.next_id;
        }
        state.next_id = state.next_id.saturating_add(1).max(1);
        let event_id = state.next_id;
        let event = Invalidation {
            version: EVENT_VERSION,
            event_id,
            resource,
            resource_id,
            // Event IDs are the single monotonic revision for this hub; a
            // domain revision can regress or collide across Agents and
            // mutation sources.
            revision: event_id,
            reset: reset.then_some(true),
        };
        // Keep only the newest notification for a key. This bounds both the
        // queue and event pressure when ingestion updates rapidly.
        state.events.retain(|stored| {
            stored.event.resource != event.resource
                || stored.event.resource_id != event.resource_id
                || stored.event.reset != event.reset
        });
        state.events.push_back(StoredEvent { event });
        while state.events.len() > self.inner.capacity {
            if let Some(removed) = state.events.pop_front() {
                state.dropped_through = state.dropped_through.max(removed.event.event_id);
            }
        }
        let id = state.next_id;
        drop(state);
        self.inner.notify.notify_waiters();
        id
    }

    /// Publish the final `server_shutdown` reset and close the hub: every
    /// stream ends after sending it, and later publishes are dropped.
    pub(crate) fn shutdown(&self) {
        let mut state = self.inner.state.lock().expect("SSE hub mutex poisoned");
        if state.closed {
            return;
        }
        state.next_id = state.next_id.saturating_add(1).max(1);
        let event_id = state.next_id;
        state.events.clear();
        state.events.push_back(StoredEvent {
            event: Invalidation::reset(event_id, ResetReason::ServerShutdown),
        });
        state.closed = true;
        self.inner.closed.store(true, Ordering::Release);
        drop(state);
        self.inner.notify.notify_waiters();
        self.inner.shutdown_notify.notify_waiters();
    }
    fn next_after(&self, cursor: &mut u64) -> Option<Invalidation<R>> {
        let state = self.inner.state.lock().expect("SSE hub mutex poisoned");
        if *cursor < state.dropped_through {
            // Only an actual bounded-buffer eviction, or a cursor from an
            // earlier process, means the cursor missed authoritative
            // notifications. Event-ID gaps caused by same-resource coalescing
            // are still replayable. A stale cursor is answered even before
            // this process publishes anything.
            let first = state
                .events
                .front()
                .map_or(state.next_id, |stored| stored.event.event_id);
            *cursor = first;
            return Some(Invalidation::reset(first, ResetReason::Collection));
        }
        let event = state
            .events
            .iter()
            .find(|stored| stored.event.event_id > *cursor)
            .map(|stored| stored.event.clone());
        if let Some(event) = &event {
            *cursor = event.event_id;
        }
        event
    }

    #[cfg(test)]
    pub(crate) fn pending_events(&self) -> Vec<Invalidation<R>> {
        self.inner
            .state
            .lock()
            .expect("SSE hub mutex poisoned")
            .events
            .iter()
            .map(|stored| stored.event.clone())
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn stream(
        &self,
        last_event_id: Option<u64>,
    ) -> impl Stream<Item = Result<Event, Infallible>> + Send + 'static + use<R> {
        let guard = self
            .try_connection_guard()
            .expect("test hub connection limit");
        let (sender, receiver) = tokio::sync::mpsc::channel(16);
        let hub = self.clone();
        let mut cursor = hub.initial_cursor(last_event_id);
        tokio::spawn(async move {
            let _connection = guard;
            loop {
                if sender.is_closed() {
                    break;
                }
                let notified = hub.inner.notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if let Some(invalidation) = hub.next_after(&mut cursor) {
                    let closing = invalidation.closes_stream();
                    if sender
                        .send(Self::format_invalidation(&invalidation))
                        .await
                        .is_err()
                        || closing
                    {
                        break;
                    }
                    continue;
                }
                if hub.is_closed() {
                    break;
                }
                tokio::select! {
                    biased;
                    _ = sender.closed() => break,
                    _ = &mut notified => {}
                }
            }
        });
        tokio_stream::wrappers::ReceiverStream::new(receiver)
    }
    /// Build the access-reset event that closes a bound stream: an
    /// `event: reset` carrying the collection-level reset payload. Shared
    /// by the Human- and Guest-bound streams so the two authorization
    /// paths cannot drift apart.
    fn reset_event() -> Result<Event, Infallible> {
        let event = Invalidation::<R>::reset(0, ResetReason::Collection);
        let data = serde_json::to_string(&event).expect("invalidation serializes");
        Ok(Event::default().event("reset").data(data))
    }

    fn spawn_bound_stream(
        &self,
        last_event_id: Option<u64>,
        db: std::sync::Arc<crate::database::ServerDatabase>,
        source: StreamAuthSource,
    ) -> Result<
        impl Stream<Item = Result<Event, Infallible>> + Send + 'static + use<R>,
        ConnectionLimitReached,
    > {
        let guard = self.try_connection_guard()?;
        let (sender, receiver) = tokio::sync::mpsc::channel(16);
        let hub = self.clone();
        let mut cursor = hub.initial_cursor(last_event_id);
        tokio::spawn(async move {
            let _connection = guard;
            let mut auth_rx = db.subscribe_auth_changes();
            let mut check = tokio::time::interval_at(
                tokio::time::Instant::now() + AUTH_CHECK_INTERVAL,
                AUTH_CHECK_INTERVAL,
            );
            check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut hold_backoff: Option<Duration> = None;
            // The HTTP guard verified auth when accepting this stream; record
            // the instant and auth epoch so an immediate burst of invalidation
            // events does not re-query the database before TTL expiry or an
            // in-process auth mutation.
            let mut last_verified: Option<(tokio::time::Instant, u64)> =
                Some((tokio::time::Instant::now(), *auth_rx.borrow()));
            loop {
                if sender.is_closed() {
                    break;
                }
                // Check shutdown before touching the database so an unreachable
                // database never blocks graceful shutdown.
                if hub.is_closed() {
                    send_shutdown_event(&hub, &sender, &mut cursor).await;
                    break;
                }

                if let Some(backoff) = hold_backoff {
                    let wait = match source.expiry() {
                        Some(expires_at) => {
                            let remaining = expires_at - crate::auth::now_utc();
                            if remaining <= time::Duration::ZERO {
                                Duration::ZERO
                            } else {
                                let ms = u64::try_from(remaining.whole_milliseconds())
                                    .unwrap_or(u64::MAX);
                                backoff.min(Duration::from_millis(ms.saturating_add(1)))
                            }
                        }
                        None => backoff,
                    };
                    if !wait.is_zero() {
                        tokio::select! {
                            biased;
                            _ = sender.closed() => break,
                            _ = hub.wait_closed() => {
                                send_shutdown_event(&hub, &sender, &mut cursor).await;
                                break;
                            }
                            _ = tokio::time::sleep(wait) => {}
                        }
                    }
                    let check_epoch = *auth_rx.borrow_and_update();
                    match check_auth_or_exit(&hub, &sender, &mut cursor, &db, &source).await {
                        AuthStep::Open => {
                            hold_backoff = None;
                            last_verified = Some((tokio::time::Instant::now(), check_epoch));
                            check.reset();
                        }
                        AuthStep::Hold => {
                            hold_backoff = Some((backoff * 2).min(HOLD_BACKOFF_MAX));
                            continue;
                        }
                        AuthStep::Exit => break,
                    }
                }

                // Register and enable the waiter before inspecting the hub state
                // so a concurrent publish cannot slip in between the empty check
                // and awaiting the notification.
                let notified = hub.inner.notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();

                if hub.is_closed() {
                    send_shutdown_event(&hub, &sender, &mut cursor).await;
                    break;
                }

                if hub.has_pending_after(cursor) {
                    // Always enforce absolute session expiry locally with zero DB cost.
                    if source
                        .expiry()
                        .is_some_and(|expires_at| crate::auth::now_utc() > expires_at)
                    {
                        let _ = sender.send(RealtimeHub::<R>::reset_event()).await;
                        break;
                    }
                    let current_epoch = *auth_rx.borrow_and_update();
                    let verification_fresh = last_verified.is_some_and(|(verified_at, epoch)| {
                        epoch == current_epoch && verified_at.elapsed() < AUTH_CHECK_INTERVAL
                    });
                    if !verification_fresh {
                        match check_auth_or_exit(&hub, &sender, &mut cursor, &db, &source).await {
                            AuthStep::Open => {
                                last_verified = Some((tokio::time::Instant::now(), current_epoch));
                                check.reset();
                            }
                            AuthStep::Hold => {
                                last_verified = None;
                                hold_backoff = Some(HOLD_BACKOFF_INITIAL);
                                continue;
                            }
                            AuthStep::Exit => break,
                        }
                    }
                    if hub.is_closed() {
                        send_shutdown_event(&hub, &sender, &mut cursor).await;
                        break;
                    }
                    if let Some(invalidation) = hub.next_after(&mut cursor) {
                        let closing = invalidation.closes_stream();
                        if sender
                            .send(Self::format_invalidation(&invalidation))
                            .await
                            .is_err()
                            || closing
                        {
                            break;
                        }
                    }
                    continue;
                }

                tokio::select! {
                    biased;
                    _ = sender.closed() => break,
                    _ = hub.wait_closed() => {
                        send_shutdown_event(&hub, &sender, &mut cursor).await;
                        break;
                    }
                    Ok(()) = auth_rx.changed() => {
                        let current_epoch = *auth_rx.borrow_and_update();
                        match check_auth_or_exit(&hub, &sender, &mut cursor, &db, &source).await {
                            AuthStep::Open => {
                                last_verified = Some((tokio::time::Instant::now(), current_epoch));
                                check.reset();
                            }
                            AuthStep::Hold => {
                                last_verified = None;
                                hold_backoff = Some(HOLD_BACKOFF_INITIAL);
                            }
                            AuthStep::Exit => break,
                        }
                    }
                    _ = &mut notified => {}
                    _ = check.tick() => {
                        let current_epoch = *auth_rx.borrow_and_update();
                        match check_auth_or_exit(&hub, &sender, &mut cursor, &db, &source).await {
                            AuthStep::Open => {
                                last_verified = Some((tokio::time::Instant::now(), current_epoch));
                            }
                            AuthStep::Hold => {
                                last_verified = None;
                                hold_backoff = Some(HOLD_BACKOFF_INITIAL);
                            }
                            AuthStep::Exit => break,
                        }
                    }
                }
            }
        });
        Ok(tokio_stream::wrappers::ReceiverStream::new(receiver))
    }

    /// Human-bound stream: closes with a `reset` event as soon as the
    /// bound Session is no longer current — revoked, past its absolute
    /// lifetime, user disabled, or role changed
    /// (revoke/disable/role-change actively close the bound Human stream). `connected_role` is the
    /// role the stream was opened with, so any role change closes it even
    /// when the route group itself would still accept the session.
    ///
    /// A Session the database cannot answer for is neither current nor ended:
    /// the stream stays open and rechecks with bounded backoff, because a
    /// restart or an unreachable database must not log a reader out.
    /// Open is not authorized, though: while the answer is missing the stream
    /// sends nothing and the cursor does not move, and the absolute lifetime
    /// `session_expires_at` (verified when the stream was opened) still ends
    /// the stream without any database answer at all.
    pub(crate) fn stream_with_session(
        &self,
        last_event_id: Option<u64>,
        db: std::sync::Arc<crate::database::ServerDatabase>,
        session_id: String,
        connected_role: String,
        session_expires_at: OffsetDateTime,
    ) -> Result<
        impl Stream<Item = Result<Event, Infallible>> + Send + 'static + use<R>,
        ConnectionLimitReached,
    > {
        self.spawn_bound_stream(
            last_event_id,
            db,
            StreamAuthSource::Session {
                session_id,
                connected_role,
                session_expires_at,
            },
        )
    }

    /// Guest-bound stream: no Human Session. It stays open while anonymous
    /// Home is enabled; disabling Guest access closes every open Guest stream
    /// with a `reset`, while a transient database read failure holds the stream
    /// open without advancing the cursor.
    pub(crate) fn stream_with_guest(
        &self,
        last_event_id: Option<u64>,
        db: std::sync::Arc<crate::database::ServerDatabase>,
    ) -> Result<
        impl Stream<Item = Result<Event, Infallible>> + Send + 'static + use<R>,
        ConnectionLimitReached,
    > {
        self.spawn_bound_stream(last_event_id, db, StreamAuthSource::Guest)
    }
}

/// Parse the browser's reconnect cursor without allowing malformed values to
/// affect authorization or stream state.
pub(crate) fn parse_last_event_id(value: Option<&str>) -> Option<u64> {
    value.and_then(|value| value.parse::<u64>().ok())
}

#[derive(Debug, Deserialize)]
pub(crate) struct CursorQuery {
    pub(crate) after: Option<String>,
}

/// An explicit Last-Event-ID wins over the first-stream URL cursor on
/// reconnect. Malformed values are ignored so they cannot affect stream
/// authorization or replay state.
pub(crate) fn parse_cursor(last_event_id: Option<&str>, after: Option<&str>) -> Option<u64> {
    parse_last_event_id(last_event_id).or_else(|| parse_last_event_id(after))
}

/// Build an SSE response (with shared keepalive) or the 503 response when the
/// global SSE stream cap is reached.
pub(crate) fn sse_response<S>(
    result: Result<S, ConnectionLimitReached>,
    request_id: &str,
) -> axum::response::Response
where
    S: Stream<Item = Result<Event, Infallible>> + Send + 'static,
{
    use axum::response::IntoResponse;
    use axum::response::sse::{KeepAlive, Sse};
    match result {
        Ok(stream) => Sse::new(stream)
            .keep_alive(
                KeepAlive::new()
                    .interval(keepalive_interval())
                    .text("keepalive"),
            )
            .into_response(),
        Err(ConnectionLimitReached) => (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(crate::http::ApiErrorBody::new(
                "sse_connection_limit_reached",
                "too many concurrent event streams",
                request_id,
            )),
        )
            .into_response(),
    }
}

/// Keepalive policy shared by the Public and Admin streams.
pub(crate) fn keepalive_interval() -> Duration {
    Duration::from_secs(15)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tempfile::tempdir;

    use crate::auth::{AuthConfig, hash_password};
    use crate::database::ServerDatabase;
    use crate::secrets::{create_pepper_file, load_pepper_file};

    use super::*;
    use tokio_stream::StreamExt;

    #[tokio::test]
    async fn coalesces_and_replays_bounded_events() {
        let hub = RealtimeHub::<AdminResource>::new(2);
        hub.publish(AdminResource::Node, Some("a"));
        hub.publish(AdminResource::Node, Some("a"));
        let mut cursor = 0;
        let event = hub.next_after(&mut cursor).unwrap();
        assert_eq!(event.revision, 2);
        assert_eq!(event.reset, None);
        assert_eq!(event.event_id, 2);

        hub.publish(AdminResource::Node, Some("b"));
        hub.publish(AdminResource::Node, Some("c"));
        let mut cursor = 0;
        let reset = hub.next_after(&mut cursor).unwrap();
        assert_eq!(reset.reset, Some(true));
        assert_eq!(reset.resource_id, None);
    }

    #[test]
    fn coalesced_id_gaps_do_not_count_as_buffer_misses() {
        let hub = RealtimeHub::<AdminResource>::new(2);
        hub.publish(AdminResource::Node, Some("a"));
        hub.publish(AdminResource::Node, Some("a"));
        hub.publish(AdminResource::Node, Some("a"));
        let mut cursor = 0;
        let event = hub.next_after(&mut cursor).unwrap();
        assert_eq!(event.revision, 3);
        assert_eq!(event.reset, None);
    }

    #[test]
    fn an_evicted_event_requires_a_collection_reset() {
        let hub = RealtimeHub::<AdminResource>::new(2);
        hub.publish(AdminResource::Node, Some("a"));
        hub.publish(AdminResource::Node, Some("b"));
        hub.publish(AdminResource::Node, Some("c"));
        let mut cursor = 0;
        let event = hub.next_after(&mut cursor).unwrap();
        assert_eq!(event.reset, Some(true));
        assert_eq!(event.resource_id, None);
    }

    #[test]
    fn a_cursor_snapshot_replays_events_published_during_rest_query() {
        let hub = RealtimeHub::<AdminResource>::new(8);
        let cursor_at_rest_start = hub.current_id();

        hub.publish(AdminResource::Node, Some("node-a"));

        let mut cursor = cursor_at_rest_start;
        let event = hub
            .next_after(&mut cursor)
            .expect("event after REST cursor");
        assert_eq!(event.resource, EventResource::Resource(AdminResource::Node));
        assert_eq!(event.resource_id.as_deref(), Some("node-a"));
    }

    #[test]
    fn reconnect_cursor_takes_precedence_over_after_cursor() {
        assert_eq!(parse_cursor(Some("17"), Some("9")), Some(17));
        assert_eq!(parse_cursor(None, Some("9")), Some(9));
        assert_eq!(parse_cursor(None, Some("not-a-cursor")), None);
    }
    #[tokio::test]
    async fn shutdown_emits_reset_and_closes_stream() {
        let hub = RealtimeHub::<AdminResource>::new(4);
        hub.shutdown();
        let mut stream = Box::pin(hub.stream(Some(0)));
        let item = tokio::time::timeout(Duration::from_secs(1), stream.next())
            .await
            .unwrap()
            .unwrap();
        assert!(item.is_ok());
        assert!(
            tokio::time::timeout(Duration::from_secs(1), stream.next())
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn a_new_stream_skips_buffered_events_until_a_new_invalidation() {
        let hub = RealtimeHub::<AdminResource>::new(4);
        hub.publish_reset(ResetReason::SiteAccessMode);
        let mut stream = Box::pin(hub.stream(None));

        assert!(
            tokio::time::timeout(Duration::from_millis(50), stream.next())
                .await
                .is_err(),
            "a fresh stream must not replay an old reset"
        );

        hub.publish(AdminResource::Network, Some("mainnet"));
        let item = tokio::time::timeout(Duration::from_secs(1), stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let _ = item;
    }

    /// The sequence lives in memory, so a restarted Server starts a new one
    /// while an open tab still holds the cursor the previous process issued.
    /// That cursor must be answered with a collection reset — never with
    /// silence until the new sequence happens to climb past it.
    #[test]
    fn a_cursor_from_an_earlier_server_process_is_answered_with_a_reset() {
        let earlier = RealtimeHub::<AdminResource>::default();
        for node in 0..40 {
            earlier.publish(AdminResource::Node, Some(format!("node-{node}")));
        }
        let kept_cursor = earlier.current_id();
        earlier.shutdown();
        // A restart takes far longer than the sequence's clock tick.
        std::thread::sleep(Duration::from_millis(2));

        let restarted = RealtimeHub::<AdminResource>::default();
        // Nothing published yet: the stale cursor is answered right away.
        let mut cursor = kept_cursor;
        let event = restarted
            .next_after(&mut cursor)
            .expect("a stale cursor is answered before any new event");
        assert_eq!(event.reset, Some(true));
        assert_eq!(event.resource_id, None);

        restarted.publish(AdminResource::Network, Some("platon-mainnet"));
        let mut cursor = kept_cursor;
        let event = restarted
            .next_after(&mut cursor)
            .expect("a stale cursor is answered once the new process publishes");
        assert_eq!(event.reset, Some(true));
        assert_eq!(event.resource_id, None);

        // The browser refetches REST after the reset and resumes from the new
        // process's own cursor, which is ahead of the one it kept.
        assert!(restarted.current_id() > kept_cursor);
        let mut cursor = restarted.current_id();
        restarted.publish(AdminResource::Node, Some("node-0"));
        let event = restarted
            .next_after(&mut cursor)
            .expect("the new process's cursor replays its own events");
        assert_eq!(event.reset, None);
        assert_eq!(event.resource_id.as_deref(), Some("node-0"));
    }

    /// The closed vocabulary changes the Rust types, never the wire: an open
    /// tab keeps parsing the same JSON.
    #[test]
    fn events_keep_their_wire_shape() {
        let hub = RealtimeHub::<PublicResource>::new(8);
        hub.publish(PublicResource::RewardWallet, None::<String>);
        hub.publish(PublicResource::Node, Some("node-a"));
        hub.publish_reset(ResetReason::SiteAccessMode);
        let wire = |hub: &RealtimeHub<PublicResource>| {
            hub.pending_events()
                .iter()
                .map(|event| serde_json::to_value(event).unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            wire(&hub),
            vec![
                serde_json::json!({"version": 1, "eventId": 1, "resource": "reward_wallet", "revision": 1}),
                serde_json::json!({"version": 1, "eventId": 2, "resource": "node", "resourceId": "node-a", "revision": 2}),
                serde_json::json!({"version": 1, "eventId": 3, "resource": "site_access_mode", "revision": 3, "reset": true}),
            ]
        );

        hub.shutdown();
        assert_eq!(
            wire(&hub),
            vec![
                serde_json::json!({"version": 1, "eventId": 4, "resource": "server_shutdown", "revision": 4, "reset": true})
            ]
        );
    }

    #[test]
    fn reset_never_contains_a_resource_id() {
        let hub = RealtimeHub::<AdminResource>::new(4);
        hub.publish_reset(ResetReason::Collection);
        let mut cursor = 0;
        let event = hub.next_after(&mut cursor).unwrap();
        assert_eq!(event.reset, Some(true));
        assert_eq!(event.resource_id, None);
        assert_eq!(parse_last_event_id(Some("12")), Some(12));
        assert_eq!(parse_last_event_id(Some("bad")), None);
    }

    async fn stream_db() -> (tempfile::TempDir, Arc<ServerDatabase>, AuthConfig) {
        let dir = tempdir().unwrap();
        let db = Arc::new(crate::test_support::test_database_in(dir.path()).await);
        let pepper_path = dir.path().join("pepper");
        create_pepper_file(&pepper_path).unwrap();
        let config = AuthConfig::development(
            load_pepper_file(&pepper_path).unwrap(),
            "http://127.0.0.1:8080".to_owned(),
        );
        let hash = hash_password(b"correct horse battery").unwrap();
        crate::auth::create_owner(&db, "admin", &hash)
            .await
            .unwrap();
        (dir, db, config)
    }

    /// A revoke must close a bound Human stream with a `reset` event
    /// (issue #47: Session revoke closes the associated
    /// Admin/Public SSE streams immediately).
    #[tokio::test]
    async fn session_revoke_closes_the_bound_stream_with_reset() {
        let (_dir, db, config) = stream_db().await;
        let (session, _) = crate::auth::login(
            &db,
            &config,
            "admin",
            "correct horse battery",
            None,
            "Unknown",
        )
        .await
        .unwrap();
        let hub = RealtimeHub::<AdminResource>::new(8);
        let mut stream = Box::pin(
            hub.stream_with_session(
                None,
                Arc::clone(&db),
                session.session_id.clone(),
                session.role.clone(),
                session.expires_at,
            )
            .unwrap(),
        );
        crate::auth::revoke_session(&db, &session.session_id)
            .await
            .unwrap();
        let item = tokio::time::timeout(Duration::from_secs(3), stream.next())
            .await
            .expect("revoke must produce a reset event")
            .expect("stream must stay open");
        assert!(item.is_ok(), "the reset event must not be an error");
        assert!(
            crate::auth::session_state(&db, &session.session_id, Some(&session.role)).await
                == crate::auth::SessionState::Ended,
            "the revoked session must no longer be current"
        );
        assert!(
            tokio::time::timeout(Duration::from_secs(3), stream.next())
                .await
                .expect("stream must close after reset")
                .is_none()
        );
    }

    /// Issue #267: a database that cannot be read must not reset a bound
    /// stream. The Session is unverified, not revoked, so the stream stays
    /// open and rechecks on the next tick.
    #[tokio::test]
    async fn unreadable_database_keeps_the_bound_stream_open() {
        let (_dir, db, config) = stream_db().await;
        let (session, _) = crate::auth::login(
            &db,
            &config,
            "admin",
            "correct horse battery",
            None,
            "Unknown",
        )
        .await
        .unwrap();
        let hub = RealtimeHub::<AdminResource>::new(8);
        let mut stream = Box::pin(
            hub.stream_with_session(
                None,
                Arc::clone(&db),
                session.session_id.clone(),
                session.role.clone(),
                session.expires_at,
            )
            .unwrap(),
        );
        db.pool().close().await;
        let item = tokio::time::timeout(Duration::from_millis(2_500), stream.next()).await;
        assert!(
            item.is_err(),
            "an unreadable database must not end the stream with a reset event"
        );
        assert_eq!(
            crate::auth::session_state(&db, &session.session_id, Some(&session.role)).await,
            crate::auth::SessionState::Unknown,
            "the recheck must report the Session as unverified, not ended"
        );
    }

    /// Issue #267: holding a stream is not an authorization. A Session whose
    /// absolute lifetime has passed ends the bound stream even when the
    /// database cannot be read at all, because the lifetime was verified when
    /// the stream was opened and is re-checked locally on every tick.
    #[tokio::test]
    async fn expired_session_closes_the_bound_stream_without_a_database_answer() {
        let (_dir, db, config) = stream_db().await;
        let (session, _) = crate::auth::login(
            &db,
            &config,
            "admin",
            "correct horse battery",
            None,
            "Unknown",
        )
        .await
        .unwrap();
        let hub = RealtimeHub::<AdminResource>::new(8);
        let mut stream = Box::pin(
            hub.stream_with_session(
                None,
                Arc::clone(&db),
                session.session_id.clone(),
                session.role.clone(),
                // The lifetime the Server verified when this stream was opened,
                // already past — as if the stream had been open long enough.
                crate::auth::now_utc() - time::Duration::seconds(1),
            )
            .unwrap(),
        );
        db.pool().close().await;
        let item = tokio::time::timeout(Duration::from_secs(3), stream.next())
            .await
            .expect("an expired Session must produce a reset event")
            .expect("stream must stay open");
        assert!(
            item.is_ok(),
            "an expired Session must end the stream even while the database is unreadable"
        );
    }

    /// A role change must close a bound Human stream even when the route
    /// group itself would still accept the session.
    #[tokio::test]
    async fn role_change_closes_the_bound_stream() {
        let (_dir, db, config) = stream_db().await;
        let (session, _) = crate::auth::login(
            &db,
            &config,
            "admin",
            "correct horse battery",
            None,
            "Unknown",
        )
        .await
        .unwrap();
        let hub = RealtimeHub::<AdminResource>::new(8);
        let mut stream = Box::pin(
            hub.stream_with_session(
                None,
                Arc::clone(&db),
                session.session_id.clone(),
                session.role.clone(),
                session.expires_at,
            )
            .unwrap(),
        );
        sqlx::query("UPDATE users SET role = 'viewer' WHERE username = 'admin'")
            .execute(db.pool())
            .await
            .unwrap();
        let item = tokio::time::timeout(Duration::from_secs(3), stream.next())
            .await
            .expect("role change must produce a reset event")
            .expect("stream must stay open");
        assert!(item.is_ok(), "the reset event must not be an error");
        assert!(
            crate::auth::session_state(&db, &session.session_id, Some(&session.role)).await
                == crate::auth::SessionState::Ended,
            "the changed role must no longer satisfy the bound role"
        );
    }

    /// Disabling anonymous Home must close every open Guest stream with a
    /// reset (anonymous Home closing closes Guest streams).
    #[tokio::test]
    async fn guest_stream_closes_when_anonymous_home_is_disabled() {
        let (_dir, db, _config) = stream_db().await;
        sqlx::query(
            "UPDATE server_settings SET setting_value = 'public' WHERE setting_key = 'site_access_mode'",
        )
        .execute(db.pool())
        .await
        .unwrap();
        let hub = RealtimeHub::<AdminResource>::new(8);
        let mut stream = Box::pin(hub.stream_with_guest(None, Arc::clone(&db)).unwrap());
        sqlx::query(
            "UPDATE server_settings SET setting_value = 'private' WHERE setting_key = 'site_access_mode'",
        )
        .execute(db.pool())
        .await
        .unwrap();
        let item = tokio::time::timeout(Duration::from_secs(3), stream.next())
            .await
            .expect("disabling guest access must produce a reset event")
            .expect("stream must stay open");
        assert!(item.is_ok(), "the reset event must not be an error");
        assert!(
            crate::auth::site_access_mode(&db).await.unwrap()
                == crate::auth::SiteAccessMode::Private,
            "anonymous Home must be disabled again"
        );
    }

    async fn wait_for_connections<R: RealtimeResource>(hub: &RealtimeHub<R>, expected: u64) {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
        while hub.active_connections() != expected {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for active_connections == {expected}, still {}",
                hub.active_connections()
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[tokio::test]
    async fn dropping_session_stream_releases_connection_immediately_while_hub_is_quiet() {
        let (_dir, db, config) = stream_db().await;
        let (session, _) = crate::auth::login(
            &db,
            &config,
            "admin",
            "correct horse battery",
            None,
            "Unknown",
        )
        .await
        .unwrap();
        let hub = RealtimeHub::<AdminResource>::new(8);
        let stream = Box::pin(
            hub.stream_with_session(
                None,
                Arc::clone(&db),
                session.session_id,
                session.role,
                session.expires_at,
            )
            .unwrap(),
        );
        wait_for_connections(&hub, 1).await;
        drop(stream);
        wait_for_connections(&hub, 0).await;
    }

    #[tokio::test]
    async fn dropping_guest_stream_releases_connection_immediately_while_hub_is_quiet() {
        let (_dir, db, _config) = stream_db().await;
        sqlx::query(
            "UPDATE server_settings SET setting_value = 'public' WHERE setting_key = 'site_access_mode'",
        )
        .execute(db.pool())
        .await
        .unwrap();
        let hub = RealtimeHub::<PublicResource>::new(8);
        let stream = Box::pin(hub.stream_with_guest(None, Arc::clone(&db)).unwrap());
        wait_for_connections(&hub, 1).await;
        drop(stream);
        wait_for_connections(&hub, 0).await;
    }

    #[tokio::test]
    async fn dropping_stream_while_database_is_unavailable_releases_connection_immediately() {
        let (_dir, db, config) = stream_db().await;
        let (session, _) = crate::auth::login(
            &db,
            &config,
            "admin",
            "correct horse battery",
            None,
            "Unknown",
        )
        .await
        .unwrap();
        let hub = RealtimeHub::<AdminResource>::new(8);
        let stream = Box::pin(
            hub.stream_with_session(
                None,
                Arc::clone(&db),
                session.session_id,
                session.role,
                session.expires_at,
            )
            .unwrap(),
        );
        wait_for_connections(&hub, 1).await;
        db.pool().close().await;
        hub.publish(AdminResource::Node, Some("trigger-hold"));
        tokio::task::yield_now().await;
        drop(stream);
        wait_for_connections(&hub, 0).await;
    }

    #[tokio::test]
    async fn shutdown_closes_bound_stream_promptly_when_database_is_unavailable() {
        let (_dir, db, config) = stream_db().await;
        sqlx::query(
            "UPDATE server_settings SET setting_value = 'public' WHERE setting_key = 'site_access_mode'",
        )
        .execute(db.pool())
        .await
        .unwrap();
        let (session, _) = crate::auth::login(
            &db,
            &config,
            "admin",
            "correct horse battery",
            None,
            "Unknown",
        )
        .await
        .unwrap();
        let admin_hub = RealtimeHub::<AdminResource>::new(8);
        let public_hub = RealtimeHub::<PublicResource>::new(8);
        let mut session_stream = Box::pin(
            admin_hub
                .stream_with_session(
                    None,
                    Arc::clone(&db),
                    session.session_id,
                    session.role,
                    session.expires_at,
                )
                .unwrap(),
        );
        let mut guest_stream =
            Box::pin(public_hub.stream_with_guest(None, Arc::clone(&db)).unwrap());

        db.pool().close().await;
        admin_hub.shutdown();
        public_hub.shutdown();

        let item = tokio::time::timeout(Duration::from_millis(500), session_stream.next())
            .await
            .expect("session stream must emit shutdown promptly while DB is unavailable")
            .expect("session stream must emit ServerShutdown before closing");
        assert!(item.is_ok());
        assert!(
            tokio::time::timeout(Duration::from_millis(500), session_stream.next())
                .await
                .expect("session stream must terminate after shutdown")
                .is_none()
        );
        wait_for_connections(&admin_hub, 0).await;

        let item = tokio::time::timeout(Duration::from_millis(500), guest_stream.next())
            .await
            .expect("guest stream must emit shutdown promptly while DB is unavailable")
            .expect("guest stream must emit ServerShutdown before closing");
        assert!(item.is_ok());
        assert!(
            tokio::time::timeout(Duration::from_millis(500), guest_stream.next())
                .await
                .expect("guest stream must terminate after shutdown")
                .is_none()
        );
        wait_for_connections(&public_hub, 0).await;
    }

    #[tokio::test]
    async fn unreadable_database_keeps_the_guest_stream_open() {
        let (_dir, db, _config) = stream_db().await;
        sqlx::query(
            "UPDATE server_settings SET setting_value = 'public' WHERE setting_key = 'site_access_mode'",
        )
        .execute(db.pool())
        .await
        .unwrap();
        let hub = RealtimeHub::<PublicResource>::new(8);
        let mut stream = Box::pin(hub.stream_with_guest(None, Arc::clone(&db)).unwrap());
        db.pool().close().await;
        let item = tokio::time::timeout(Duration::from_millis(2_500), stream.next()).await;
        assert!(
            item.is_err(),
            "an unreadable database must not end the guest stream with a reset event"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rapid_publishes_never_lose_wakeups() {
        let (_dir, db, config) = stream_db().await;
        let (session, _) = crate::auth::login(
            &db,
            &config,
            "admin",
            "correct horse battery",
            None,
            "Unknown",
        )
        .await
        .unwrap();
        let hub = RealtimeHub::<AdminResource>::new(64);
        let mut stream = Box::pin(
            hub.stream_with_session(
                None,
                Arc::clone(&db),
                session.session_id,
                session.role,
                session.expires_at,
            )
            .unwrap(),
        );
        wait_for_connections(&hub, 1).await;

        for round in 0..50 {
            let expected_id = hub.publish(AdminResource::Node, Some(format!("node-{round}")));
            let item = tokio::time::timeout(Duration::from_millis(250), stream.next())
                .await
                .unwrap_or_else(|_| panic!("round {round} timed out waiting for wakeup"))
                .expect("stream must stay open")
                .expect("event must serialize");
            let debug_text = format!("{item:?}");
            assert!(
                debug_text.contains(&expected_id.to_string()),
                "round {round}: expected event id {expected_id} in {debug_text}"
            );
        }
    }

    #[tokio::test]
    async fn shared_connection_limit_caps_concurrent_streams_across_hubs_and_recovers_on_drop() {
        let (_dir, db, config) = stream_db().await;
        sqlx::query(
            "UPDATE server_settings SET setting_value = 'public' WHERE setting_key = 'site_access_mode'",
        )
        .execute(db.pool())
        .await
        .unwrap();
        let (session, _) = crate::auth::login(
            &db,
            &config,
            "admin",
            "correct horse battery",
            None,
            "Unknown",
        )
        .await
        .unwrap();
        let limit = SseConnectionLimit::new(2);
        let public_hub = RealtimeHub::<PublicResource>::new_with_limit(8, limit.clone());
        let admin_hub = RealtimeHub::<AdminResource>::new_with_limit(8, limit);

        let public_stream = Box::pin(
            public_hub
                .stream_with_guest(None, Arc::clone(&db))
                .expect("first stream fits limit"),
        );
        let admin_stream = Box::pin(
            admin_hub
                .stream_with_session(
                    None,
                    Arc::clone(&db),
                    session.session_id.clone(),
                    session.role.clone(),
                    session.expires_at,
                )
                .expect("second stream fits limit"),
        );

        assert!(
            public_hub.stream_with_guest(None, Arc::clone(&db)).is_err(),
            "public hub must reject stream above shared cap"
        );
        assert!(
            admin_hub
                .stream_with_session(
                    None,
                    Arc::clone(&db),
                    session.session_id.clone(),
                    session.role.clone(),
                    session.expires_at,
                )
                .is_err(),
            "admin hub must reject stream above shared cap"
        );

        drop(public_stream);
        wait_for_connections(&public_hub, 0).await;

        let reopened = admin_hub.stream_with_session(
            None,
            Arc::clone(&db),
            session.session_id,
            session.role,
            session.expires_at,
        );
        assert!(
            reopened.is_ok(),
            "dropping a stream on one hub must free capacity for the other hub"
        );
        drop(reopened);
        drop(admin_stream);
        wait_for_connections(&admin_hub, 0).await;
    }

    #[tokio::test]
    async fn session_revoke_wakes_bound_stream_immediately_without_waiting_for_poll_tick() {
        let (_dir, db, config) = stream_db().await;
        let (session, _) = crate::auth::login(
            &db,
            &config,
            "admin",
            "correct horse battery",
            None,
            "Unknown",
        )
        .await
        .unwrap();
        let hub = RealtimeHub::<AdminResource>::new(8);
        let mut stream = Box::pin(
            hub.stream_with_session(
                None,
                Arc::clone(&db),
                session.session_id.clone(),
                session.role.clone(),
                session.expires_at,
            )
            .unwrap(),
        );
        wait_for_connections(&hub, 1).await;
        let started = tokio::time::Instant::now();
        crate::auth::revoke_session(&db, &session.session_id)
            .await
            .unwrap();
        let item = tokio::time::timeout(Duration::from_millis(250), stream.next())
            .await
            .expect("auth watch must close stream well before the 1s fallback poll tick")
            .expect("stream must emit reset event");
        assert!(item.is_ok());
        assert!(
            started.elapsed() < Duration::from_millis(250),
            "revoke wakeup took {:?}, expected event-driven wakeup",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn guest_streams_coalesce_auth_checks_across_concurrent_burst() {
        let (_dir, db, _config) = stream_db().await;
        sqlx::query(
            "UPDATE server_settings SET setting_value = 'public' WHERE setting_key = 'site_access_mode'",
        )
        .execute(db.pool())
        .await
        .unwrap();
        let hub = RealtimeHub::<PublicResource>::new(32);
        let mut streams = Vec::new();
        for _ in 0..16 {
            streams.push(Box::pin(
                hub.stream_with_guest(None, Arc::clone(&db)).unwrap(),
            ));
        }
        wait_for_connections(&hub, 16).await;
        // Rapid burst of 5 invalidation events while streams are freshly verified.
        for round in 0..5 {
            hub.publish(PublicResource::Node, Some(format!("node-{round}")));
            for stream in &mut streams {
                let item = tokio::time::timeout(Duration::from_millis(250), stream.next())
                    .await
                    .expect("invalidation must arrive promptly")
                    .expect("stream must remain open");
                assert!(item.is_ok());
            }
        }
        assert_eq!(
            db.guest_auth_db_checks(),
            0,
            "freshly accepted guest streams must not query DB for a burst of invalidations within TTL"
        );
        // Even after a raw epoch bump, 16 concurrent guest streams share ONE DB check.
        db.notify_auth_changed();
        for stream in &mut streams {
            // Drain happens only if closed; wait briefly for all streams to process auth_rx.
            let _ = stream;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            db.guest_auth_db_checks() <= 2,
            "coalesced guest check must avoid 16 per-stream queries, got {}",
            db.guest_auth_db_checks()
        );
        drop(streams);
        wait_for_connections(&hub, 0).await;
    }
}
