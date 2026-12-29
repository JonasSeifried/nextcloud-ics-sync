# Sync design

One-way mirror of an ICS feed into one Nextcloud calendar. Never touches events it did not create.

## Pipeline

`feed` / `nextcloud::api` download text -> `ical` parses it losslessly -> `event_group` groups events by UID
-> `plan` (pure) decides uploads and deletes -> `nextcloud::api` executes them -> `lib` reports.

## Rules

1. **Lossless iCalendar.** Parse raw bytes (`parse_bytes`), since a fold may split a UTF-8 character. Components keep their unfolded content lines verbatim. Nothing is invented (no generated
   DTSTAMP or UID). A leading UTF-8 BOM is ignored; CRLF and LF are accepted. A body may hold several `VCALENDAR`
   blocks; all are merged. Unbalanced BEGIN/END, a truncated body, or no `VCALENDAR` at all is an error: a sync must
   never delete events because of a partial feed. Output uses CRLF and folds at 75 octets on UTF-8 boundaries.
2. **Groups.** All VEVENTs with one UID (recurring master plus `RECURRENCE-ID` overrides) form one group and one
   upload. Master first, overrides sorted by RECURRENCE-ID. Exact duplicates by (UID, RECURRENCE-ID) are reduced:
   the last one wins. An override without a master is still uploaded. Events without a UID are skipped with a warning.
3. **Key.** The key is the unescaped UID, percent-encoded, with `%2F` replaced by `-`. Uploaded events carry the key
   as their UID, and the resource is `{calendar_url}{key}.ics`. This matches what versions <= 1.0.1 wrote. UIDs read
   back from Nextcloud are already keys and must not be encoded again.
4. **Timezones.** Each upload includes exactly the VTIMEZONEs its events (nested alarms included) reference by TZID
   and that the feed defines, one per TZID.
5. **No invitations.** Every ORGANIZER and ATTENDEE gets `SCHEDULE-AGENT=CLIENT` (replacing an existing value) so
   that Nextcloud does not send invitation mail. Parameters may contain quoted `:` and `;`, names a group prefix (`ITEM1.ATTENDEE`). Every PUT and DELETE also
   sends `x-nc-scheduling: false`: events stored by 1.0.x lack the parameter, and replacing or deleting them would
   otherwise mail cancellations to all attendees.
6. **Tags on every uploaded VEVENT.** `X-SYNCED:TRUE`; `X-NC-ICS-SYNC-FEED:<FEED_ID>` when FEED_ID is set;
   `X-NC-ICS-SYNC-KEY:<key>`; `X-NC-ICS-SYNC-HASH:<hex>`. The feed's own copies of these properties are removed first.
7. **Hash.** SHA-256 over a format version plus the outgoing group (events and timezones), excluding DTSTAMP and the
   hash property, independent of property order. Never computed from server text.
8. **Unchanged** means: the server group's hash equals ours, and the LAST-MODIFIED values of both groups are equal.
   The second check restores events that were edited in Nextcloud.
9. **Ownership.** A server group is synced if a VEVENT has `X-SYNCED`, any key tag equals
   the UID (a copy made in Nextcloud has a new UID), and the UID is exactly
   a key we could have written: `%64entist` is not, but the server would decode it to the name `dentist.ics`. It is *ours* if it is synced and its feed tag
   equals our FEED_ID (both absent counts as equal).
   - Delete: only ours, when the key is absent from the feed.
   - Upload when the server has the key: ours -> compare; synced without feed tag while we have a FEED_ID -> adopt
     (upload); tagged with another feed -> skip; not synced at all -> skip (it is the user's own event).
   - `delete-synced-events` deletes only ours.
10. **Empty feed.** If the feed has no usable events and there is something to delete, fail without changing anything,
    unless `ALLOW_EMPTY_FEED=true`.
11. **Execution.** At most `MAX_CONCURRENT_REQUESTS` (default 4, minimum 1) requests in flight. Uploads, then deletes.
    One failure never stops the rest; all failures are reported at the end and the exit code is non-zero.
    After 5 events in a row for which Nextcloud was unavailable (no connection, timeout, 429, 502, 503, 504), ask
    for the calendar's properties. If that works, the events are the problem: continue. Otherwise finish the running
    requests, start no more uploads or deletes, and report how many were not attempted. A 500 does not count.
    Timeouts: 10 s to connect, 5 min for the feed and the export, 60 s for others. Responses over 256 MiB are errors.
    Retry up to 3 attempts with backoff on connection errors, timeouts, 423, 429 and 5xx (honour Retry-After, capped at 30 s).
    The export does not show file names, so before replacing or deleting `{key}.ics` the tool fetches it, checks that
    it has this UID and that rule 9 still allows the change (another feed may have adopted it), and sends its ETag as
    `If-Match`. One PROPFIND returns the event (`calendar-data`) and the ETag (`getetag`), so both belong to the same
    version. The ETag header is not usable: proxies that compress responses change it (`W/"...-gzip"`). An answer
    without ETag is a failure. If the event is missing, is another one, or
    changed in between, the event is "skipped". So is a PUT rejected because the UID exists under another name. A PUT
    for a key missing from the export sends `If-None-Match: *`; a 412 means the file name is taken and is "skipped".
    Skips are warnings, not failures.
    After a 412 for an `If-Match`, the tool fetches the event again. If its ETag is still the same, nothing changed and
    every later sync would be refused too (a proxy alters the request), so this is a failure instead of a skip.
12. **Secrets.** The feed URL is a secret: only scheme and host may appear in logs or errors, including text from
    reqwest and Debug output. Any variable `NAME` can be given as `NAME_FILE` (path to a file, trailing newline
    trimmed); setting both is an error.
13. **Calendar list.** `fetch-calendars` shows only resources of type `cal:calendar`: no subscriptions, which are
    read-only, and no inbox, outbox or trash bin. Nextcloud reports deleted calendars as normal ones unless the request
    asks for more than the resource type, so it also asks for `nc:deleted-at`.
