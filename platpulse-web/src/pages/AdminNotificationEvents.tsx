import { Link, useParams, useSearchParams } from 'react-router'

import { AdminApiError, useAdminNotificationEvent, useAdminNotificationEvents } from '../api/admin'
import type { NotificationEventItem } from '../api/generated'
import { useAuth } from '../auth/AuthContext'
import { StatusBadge, formatObservedAt } from '../components/StatusBadge'
import { Button } from '../components/ui/button'
import { Empty } from '../components/ui/empty'
import { Select } from '../components/ui/input'
import {
  NotificationSectionNav,
  deliveryStateTone,
  errorMessage,
  shortId,
} from './notificationShared'
import {
  ADMIN_PAGE_TITLE,
  ADMIN_ROW,
  ADMIN_SECONDARY,
  ADMIN_TD,
  ADMIN_TH,
  AdminPageHeader,
  AdminPanel,
  AdminToolbar,
  AdminToolbarField,
} from '../components/AdminPage'

const EVENT_KINDS = ['all', 'incident', 'test'] as const

function readKind(search: URLSearchParams): string {
  const value = search.get('kind') ?? 'all'
  return value === 'incident' || value === 'test' ? value : 'all'
}

function readLimit(search: URLSearchParams): number {
  const value = Number.parseInt(search.get('limit') ?? '', 10)
  return Number.isFinite(value) && value > 0 && value <= 100 ? value : 50
}

function eventSubject(event: NotificationEventItem): string {
  if (!event.subjectKind || !event.subjectKey) return 'None'
  return event.subjectKind + ' · ' + event.subjectKey
}

function DeliveriesCell({ event }: { event: NotificationEventItem }) {
  if (event.deliveries.length === 0) return <span className="text-muted-foreground">None</span>
  return (
    <span className="flex flex-wrap gap-1">
      {event.deliveries.map((delivery) => (
        <StatusBadge
          key={delivery.deliveryId}
          status={delivery.state}
          tone={deliveryStateTone(delivery.state)}
        />
      ))}
    </span>
  )
}

export default function AdminNotificationEvents() {
  const { generation } = useAuth()
  const [search, setSearch] = useSearchParams()
  const kind = readKind(search)
  const limit = readLimit(search)
  const before = search.get('before') ?? ''
  const events = useAdminNotificationEvents(generation, {
    eventKind: kind === 'all' ? undefined : kind,
    before: before.length > 0 ? before : undefined,
    limit,
  })

  function setParam(key: string, value: string | null) {
    const next = new URLSearchParams(search)
    if (value === null) next.delete(key)
    else next.set(key, value)
    if (key !== 'before') next.delete('before')
    setSearch(next, { replace: false })
  }

  const nextBefore = events.data?.nextBefore ?? null

  return (
    <div className="space-y-6">
      <div className="space-y-3">
        <AdminPageHeader
          title="Notification Events"
          description="Every event the Server recorded, including the suppression decision and the Delivery rows it produced. A suppressed delivery is terminal and never retryable."
        />
        <NotificationSectionNav />
      </div>

      <AdminToolbar label="Notification event filters">
        <AdminToolbarField label="Event kind" htmlFor="event-kind-filter">
          <Select
            id="event-kind-filter"
            className="min-h-11"
            value={kind}
            onChange={(event) => setParam('kind', event.target.value === 'all' ? null : event.target.value)}
          >
            {EVENT_KINDS.map((value) => (
              <option key={value} value={value}>
                {value}
              </option>
            ))}
          </Select>
        </AdminToolbarField>
        <AdminToolbarField label="Page size" htmlFor="event-limit-filter">
          <Select
            id="event-limit-filter"
            className="min-h-11"
            value={String(limit)}
            onChange={(event) => setParam('limit', event.target.value)}
          >
            {[25, 50, 100].map((value) => (
              <option key={value} value={value}>
                {value}
              </option>
            ))}
          </Select>
        </AdminToolbarField>
        {before.length > 0 && (
          <Button variant="outline" size="sm" className="min-h-11" onClick={() => setParam('before', null)}>
            Back to newest
          </Button>
        )}
        <Button
          variant="outline"
          size="sm"
          className="min-h-11"
          disabled={!nextBefore}
          onClick={() => setParam('before', nextBefore)}
        >
          Older events
        </Button>
      </AdminToolbar>

      {!events.data && events.isPending && (
        <p role="status" className="text-sm">
          <StatusBadge status="Starting" tone="neutral" /> Loading the notification events…
        </p>
      )}
      {!events.data && events.isError && (
        <div role="alert" className="space-y-2 text-sm">
          <p>{errorMessage(events.error, 'Unable to load the notification events')}</p>
          <Button variant="link" size="sm" onClick={() => void events.refetch()}>
            Try again
          </Button>
        </div>
      )}
      {events.data && events.isRefetchError && (
        <p role="alert" className="text-sm">
          Failed to refresh; showing the last successful notification events.
        </p>
      )}
      {events.data && events.data.items.length === 0 && (
        <AdminPanel title="Notification events" count={0}>
          <Empty description="No notification events match the current filters. Events appear here when the Server records an incident notification or a controlled test." />
        </AdminPanel>
      )}
      {events.data && events.data.items.length > 0 && (
        <AdminPanel
          title="Notification events"
          count={events.data.items.length}
          flush
        >
          <div className="overflow-x-auto">
            <table data-stack data-slot="notification-events-table" className="w-full text-sm">
              <caption className="sr-only">Notification events</caption>
              <thead>
                <tr className="border-b border-border/60">
                  <th scope="col" className={ADMIN_TH}>
                    Created
                  </th>
                  <th scope="col" className={ADMIN_TH}>
                    Kind
                  </th>
                  <th scope="col" className={ADMIN_TH}>
                    Severity
                  </th>
                  <th scope="col" className={ADMIN_TH}>
                    Subject
                  </th>
                  <th scope="col" className={ADMIN_TH}>
                    Summary
                  </th>
                  <th scope="col" className={ADMIN_TH}>
                    Deliveries
                  </th>
                </tr>
              </thead>
              <tbody>
                {events.data.items.map((event) => (
                  <tr key={event.eventId} className={ADMIN_ROW}>
                    <th scope="row" data-label="Created" className={ADMIN_TD + ' min-w-0 text-left font-normal'}>
                      <Link className="inline-flex min-h-11 items-center underline underline-offset-4" to={'/admin/notifications/events/' + event.eventId}>
                        {shortId(event.eventId)}
                      </Link>
                      <span className={'block ' + ADMIN_SECONDARY}>
                        {formatObservedAt(event.createdAt)}
                      </span>
                    </th>
                    <td data-label="Kind" className={ADMIN_TD + ' min-w-0'}>
                      {event.eventKind}
                    </td>
                    <td data-label="Severity" className={ADMIN_TD + ' min-w-0'}>
                      <StatusBadge
                        status={event.severity}
                        tone={event.severity === 'critical' ? 'error' : undefined}
                      />
                    </td>
                    <td data-label="Subject" className={ADMIN_TD + ' min-w-0'}>
                      {eventSubject(event)}
                    </td>
                    <td data-label="Summary" className={ADMIN_TD + ' min-w-0 break-words'}>
                      {event.summary}
                    </td>
                    <td data-label="Deliveries" className={ADMIN_TD + ' min-w-0'}>
                      <DeliveriesCell event={event} />
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        </AdminPanel>
      )}
    </div>
  )
}

export function AdminNotificationEventDetailPage() {
  const { eventId = '' } = useParams()
  const { generation } = useAuth()
  const query = useAdminNotificationEvent(generation, eventId)
  const notFound =
    query.error instanceof AdminApiError &&
    (query.error.code === 'notification_event_not_found' || query.error.code === 'not_found')

  if (notFound) {
    return (
      <div className="space-y-6">
        <h1 className={ADMIN_PAGE_TITLE}>Notification Event not found</h1>
        <p className="text-sm text-muted-foreground">
          The Server has no notification event with this id. It may have been pruned, or the link is stale.
        </p>
        <Link
          className="inline-flex min-h-11 items-center text-sm font-medium underline-offset-4 hover:underline"
          to="/admin/notifications/events">
          Back to notification events
        </Link>
      </div>
    )
  }

  const event = query.data

  return (
    <div className="space-y-6">
      <AdminPageHeader
        title={'Notification Event ' + shortId(eventId)}
        actions={
          <Link
            className="inline-flex min-h-11 items-center text-sm font-medium underline-offset-4 hover:underline"
            to="/admin/notifications/events">
            Back to notification events
          </Link>
        }
      />

      {!event && query.isPending && (
        <p role="status" className="text-sm">
          <StatusBadge status="Starting" tone="neutral" /> Loading the notification event…
        </p>
      )}
      {!event && query.isError && (
        <div role="alert" className="space-y-2 text-sm">
          <p>{errorMessage(query.error, 'Unable to load the notification event')}</p>
          <Button variant="link" size="sm" onClick={() => void query.refetch()}>
            Try again
          </Button>
        </div>
      )}
      {event && (
        <>
          {query.isRefetchError && (
            <p role="alert" className="text-sm">
              Failed to refresh; showing the last successful notification event.
            </p>
          )}
          <AdminPanel title="Event">
            <dl className="grid grid-cols-1 gap-3 sm:grid-cols-2">
              <div className="min-w-0">
                <dt className="text-xs font-medium tracking-wider text-muted-foreground">Event id</dt>
                <dd className="mt-0.5 min-w-0 break-words font-mono text-sm">{event.eventId}</dd>
              </div>
              <div className="min-w-0">
                <dt className="text-xs font-medium tracking-wider text-muted-foreground">Recorded at</dt>
                <dd className="mt-0.5 min-w-0 break-words text-sm">{formatObservedAt(event.createdAt)}</dd>
              </div>
              <div className="min-w-0">
                <dt className="text-xs font-medium tracking-wider text-muted-foreground">Kind</dt>
                <dd className="mt-0.5 min-w-0 break-words text-sm">{event.eventKind}</dd>
              </div>
              <div className="min-w-0">
                <dt className="text-xs font-medium tracking-wider text-muted-foreground">Severity</dt>
                <dd className="mt-0.5 min-w-0 break-words text-sm">{event.severity}</dd>
              </div>
              <div className="min-w-0">
                <dt className="text-xs font-medium tracking-wider text-muted-foreground">Incident</dt>
                <dd className="mt-0.5 min-w-0 break-words text-sm">
                  {event.incidentId ? (
                    <Link className="inline-flex min-h-11 items-center underline underline-offset-4" to={'/admin/alerts/incidents/' + event.incidentId}>
                      {shortId(event.incidentId)}
                    </Link>
                  ) : (
                    'None'
                  )}
                </dd>
              </div>
              <div className="min-w-0">
                <dt className="text-xs font-medium tracking-wider text-muted-foreground">Rule key</dt>
                <dd className="mt-0.5 min-w-0 break-words text-sm">{event.ruleKey ?? 'None'}</dd>
              </div>
              <div className="min-w-0">
                <dt className="text-xs font-medium tracking-wider text-muted-foreground">Subject</dt>
                <dd className="mt-0.5 min-w-0 break-words text-sm">
                  {event.subjectKind && event.subjectKey
                    ? event.subjectKind + ' · ' + event.subjectKey
                    : 'None'}
                </dd>
              </div>
              <div className="min-w-0 sm:col-span-2">
                <dt className="text-xs font-medium tracking-wider text-muted-foreground">Summary</dt>
                <dd className="mt-0.5 min-w-0 break-words text-sm">{event.summary}</dd>
              </div>
            </dl>
          </AdminPanel>

          <AdminPanel
            title="Deliveries"
            count={event.deliveries.length}
            flush={event.deliveries.length > 0}
          >
            {event.deliveries.length === 0 ? (
              <Empty description="This event produced no Delivery rows. A channel may be unconfigured, or the delivery was suppressed before any handoff." />
            ) : (
              <div className="overflow-x-auto">
                <table data-stack data-slot="notification-event-deliveries-table" className="w-full text-sm">
                  <caption className="sr-only">Deliveries for this notification event</caption>
                  <thead>
                    <tr className="border-b border-border/60">
                      <th scope="col" className={ADMIN_TH}>
                        Delivery
                      </th>
                      <th scope="col" className={ADMIN_TH}>
                        Channel
                      </th>
                      <th scope="col" className={ADMIN_TH}>
                        Destination
                      </th>
                      <th scope="col" className={ADMIN_TH}>
                        State
                      </th>
                      <th scope="col" className={ADMIN_TH}>
                        Attempts
                      </th>
                      <th scope="col" className={ADMIN_TH}>
                        Last result
                      </th>
                    </tr>
                  </thead>
                  <tbody>
                    {event.deliveries.map((delivery) => (
                      <tr key={delivery.deliveryId} className={ADMIN_ROW}>
                        <th scope="row" data-label="Delivery" className={ADMIN_TD + ' min-w-0 text-left font-normal'}>
                          <Link className="inline-flex min-h-11 items-center underline underline-offset-4" to={'/admin/notifications/deliveries/' + delivery.deliveryId}>
                            {shortId(delivery.deliveryId)}
                          </Link>
                        </th>
                        <td data-label="Channel" className={ADMIN_TD + ' min-w-0'}>
                          {delivery.channelKind}
                        </td>
                        <td data-label="Destination" className={ADMIN_TD + ' min-w-0 font-mono text-xs'}>
                          {delivery.destination}
                        </td>
                        <td data-label="State" className={ADMIN_TD + ' min-w-0'}>
                          <StatusBadge status={delivery.state} tone={deliveryStateTone(delivery.state)} />
                        </td>
                        <td data-label="Attempts" className={ADMIN_TD + ' min-w-0'}>
                          {String(delivery.attemptCount)}
                        </td>
                        <td data-label="Last result" className={ADMIN_TD + ' min-w-0 break-words'}>
                          {delivery.lastResult ?? 'None'}
                        </td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            )}
          </AdminPanel>
        </>
      )}
    </div>
  )
}
