#!/usr/bin/env bash
# End-to-end test against a disposable Nextcloud. Needs Docker, curl and cargo.
# Usage: tests/e2e/run.sh   (E2E_NEXTCLOUD_IMAGE selects another Nextcloud image)
# The tool talks to Nextcloud through two proxies that change ETags. E2E_DIRECT=1 leaves them out.
set -Eeuo pipefail
trap 'echo "   error in line $LINENO: $BASH_COMMAND" >&2' ERR

cd "$(dirname "${BASH_SOURCE[0]}")"
here=$PWD
work=$(mktemp -d)
project="nextcloud-ics-sync-e2e-$$"
password="e2e-User-pw-1"
year=$(($(date +%Y) + 1)) # Nextcloud sends no mail for past events.

# ------------------------------------------------------------------- helpers

# Git Bash must not rewrite paths that are meant for the containers.
compose() { MSYS_NO_PATHCONV=1 docker compose -p "$project" -f compose.yml "$@"; }

cleanup() {
    status=$?
    trap - EXIT
    if [ "$status" -ne 0 ]; then
        echo "FAILED. Last output of the tool:" >&2
        cat "$work/log" >&2 2>/dev/null || true
    fi
    cd "$here"
    compose down --volumes --remove-orphans --timeout 1 >/dev/null 2>&1 || true
    rm -rf "$work"
    exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

step() { echo "== $*"; }

fail() {
    echo "   FAIL: $*" >&2
    exit 1
}

pass() { echo "   ok: $*"; }

occ() { compose exec -T -u www-data -e OC_PASS="$password" nextcloud php occ "$@"; }

wait_for() { # url text
    for _ in $(seq 120); do
        if curl -s --max-time 5 "$1" | grep -q "$2"; then return; fi
        sleep 1
    done
    fail "$1 did not become ready"
}

# dav USER METHOD PATH [curl arguments]: prints the body, then the status in the last line.
dav() {
    local user=$1 method=$2 path=$3
    shift 3
    curl -s --max-time 60 -u "$user:$password" -X "$method" -w '\n%{http_code}' "$@" \
        "$nextcloud/remote.php/dav/calendars/$user/$path"
}

# put NAME, body on stdin: stores an event without the help of the tool.
put() {
    local answer
    answer=$(dav alice PUT "feed/$1.ics" -H 'Content-Type: text/calendar' --data-binary @-)
    case $(tail -n 1 <<<"$answer") in
    201 | 204) ;;
    *) fail "PUT $1: $answer" ;;
    esac
}

stored() { dav alice GET "feed/$1.ics" | tr -d '\r' | sed -e ':a' -e 'N' -e '$!ba' -e 's/\n[ \t]//g'; }

status_of() { dav alice GET "feed/$1.ics" | tail -n 1; }

has() { # name text
    local text
    text=$(stored "$1")
    [[ $text == *"$2"* ]] || fail "$1 has no '$2': $text"
}

has_not() { # name text
    local text
    text=$(stored "$1")
    [[ $text != *"$2"* ]] || fail "$1 still has '$2'"
}

# Changes with every write to the calendar.
sync_token() { dav alice PROPFIND "feed/" -H 'Depth: 0' | grep -oE '<cs:getctag>[^<]+'; }

in_trash() { # uid
    dav alice REPORT "trashbin/objects/" -H 'Depth: 1' -H 'Content-Type: application/xml' \
        --data '<c:calendar-query xmlns:c="urn:ietf:params:xml:ns:caldav"><d:prop xmlns:d="DAV:"><c:calendar-data/></d:prop><c:filter><c:comp-filter name="VCALENDAR"><c:comp-filter name="VEVENT"/></c:comp-filter></c:filter></c:calendar-query>' |
        grep -q "UID:$1"
}

mail_subjects() { curl -s "$mailpit/api/v1/messages" | grep -oE '"Subject":"[^"]*"' || true; }

clear_mails() { curl -s -X DELETE "$mailpit/api/v1/messages" >/dev/null; }

expect_mails() { # count, subject
    local subjects
    for _ in $(seq 20); do
        subjects=$(mail_subjects)
        if [ "$(grep -c "$2" <<<"$subjects")" -eq "$1" ]; then return; fi
        sleep 0.5
    done
    fail "expected $1 mails '$2', got: $subjects"
}

no_mails() {
    sleep 2
    [ -z "$(mail_subjects)" ] || fail "$1 sent mail: $(mail_subjects)"
    pass "no mail after $1"
}

# Runs the tool with only the given environment. Output goes to $work/log.
# One request at a time: the SQLite database of the test server sometimes stays locked otherwise.
tool() {
    (
        cd "$work"
        env -i PATH="$PATH" SYSTEMROOT="${SYSTEMROOT:-}" NO_PROXY=127.0.0.1 RUST_LOG=info \
            NEXTCLOUD_URL="$entry" NEXTCLOUD_USERNAME=alice NEXTCLOUD_PASSWORD="$password" \
            CALENDAR_ID=feed ICS_URL="$feed/feed-e2e-secret.ics" \
            MAX_CONCURRENT_REQUESTS=1 \
            "$binary" "$@"
    ) >"$work/log" 2>&1 || fail "the tool failed"
    if grep -q "e2e-secret" "$work/log"; then fail "the feed URL is in the output"; fi
}

expect_log() { grep -q -- "$1" "$work/log" || fail "no '$1' in the output"; }

# --------------------------------------------------------------- event fixtures

# event UID SUMMARY [extra lines]
event() {
    printf '%s\n' BEGIN:VEVENT "UID:$1" "DTSTAMP:$stamp" \
        "DTSTART;TZID=Europe/Berlin:${year}0301T100000" \
        "DTEND;TZID=Europe/Berlin:${year}0301T110000" "SUMMARY:$2"
    if [ $# -gt 2 ]; then printf '%s\n' "${@:3}"; fi
    echo END:VEVENT
}

calendar() { # components on stdin
    printf '%s\n' BEGIN:VCALENDAR VERSION:2.0 PRODID:-//e2e//EN \
        BEGIN:VTIMEZONE TZID:Europe/Berlin \
        BEGIN:DAYLIGHT DTSTART:19810329T020000 'RRULE:FREQ=YEARLY;BYMONTH=3;BYDAY=-1SU' \
        TZOFFSETFROM:+0100 TZOFFSETTO:+0200 TZNAME:CEST END:DAYLIGHT \
        BEGIN:STANDARD DTSTART:19961027T030000 'RRULE:FREQ=YEARLY;BYMONTH=10;BYDAY=-1SU' \
        TZOFFSETFROM:+0200 TZOFFSETTO:+0100 TZNAME:CET END:STANDARD \
        END:VTIMEZONE
    cat
    echo END:VCALENDAR
}

stamp=20260101T000000Z
modified=LAST-MODIFIED:20260101T000000Z
# The Nextcloud user is the organizer, one attendee has an account, the other has not.
people=(
    'ORGANIZER;CN=Alice:mailto:alice@example.test'
    'ATTENDEE;PARTSTAT=NEEDS-ACTION;RSVP=TRUE:mailto:bob@example.test'
    'ATTENDEE;PARTSTAT=NEEDS-ACTION;RSVP=TRUE:mailto:guest@external.test'
)

publish_feed() { # components on stdin
    calendar | sed 's/$/\r/' | compose exec -T feed sh -c 'cat > /www/feed-e2e-secret.ics'
}

meeting() { event "meeting@example.test" "$1" "$modified" "${people[@]}"; }
undated() { event "undated/1" "undated original" "${people[@]}"; }
stale() { event "stale@example.test" "stale" "${people[@]}"; }
series() {
    event series "series" "RRULE:FREQ=DAILY;COUNT=5" "${people[@]}"
    event series "series moved" "RECURRENCE-ID;TZID=Europe/Berlin:${year}0303T100000" "${people[@]}"
}

# ----------------------------------------------------------------------- setup

step "Building"
(cd ../.. && cargo build --quiet)
target=$(cd ../.. && cargo metadata --no-deps --format-version 1 |
    grep -oE '"target_directory":"[^"]*"' | cut -d'"' -f4 | sed 's/\\\\/\//g')
binary="$target/debug/nextcloud-ics-sync"

step "Starting Nextcloud"
compose up --detach --quiet-pull 2>"$work/log" || fail "docker compose up"
nextcloud="http://$(compose port nextcloud 80)"
mailpit="http://$(compose port mailpit 8025)"
feed="http://$(compose port feed 80)"
wait_for "$nextcloud/status.php" '"installed":true'
entry=$nextcloud
if [ -z "${E2E_DIRECT:-}" ]; then
    entry="http://$(compose port proxy 80)"
    wait_for "$entry/status.php" '"installed":true'
fi
wait_for "$mailpit/api/v1/messages" total
for user in alice bob; do
    occ user:add --password-from-env "$user" >/dev/null
    occ user:setting "$user" settings email "$user@example.test"
done
dav alice MKCALENDAR feed/ >/dev/null
curl -s "$nextcloud/status.php" | grep -oE '"versionstring":"[^"]*"'

# ------------------------------------------------------------------------ tests

step "Control: this setup sends mail for events the tool did not write"
event control "control" "${people[@]}" | calendar | put control
expect_mails 2 "Invitation: control"
event control "control 2" "${people[@]}" SEQUENCE:1 | calendar | put control
expect_mails 2 "control 2"
clear_mails
dav alice DELETE feed/control.ics >/dev/null
expect_mails 2 "Cancelled: "
clear_mails
pass "invitation, update and cancellation arrive"

step "Fetch"
dav alice MKCALENDAR trashed/ >/dev/null
dav alice DELETE trashed/ >/dev/null
tool fetch
expect_log "Available Calendars: .*feed"
for name in trashed trashbin inbox outbox; do
    if grep -q "$name" "$work/log"; then fail "$name is listed: $(cat "$work/log")"; fi
done
pass "calendars are listed, without the deleted one and special folders"

step "Create"
event private "private" | calendar | put private
{
    meeting "first title"
    undated
    stale
    series
} | publish_feed
tool
expect_log "4 uploaded, 0 deleted"
has meeting%40example.test "SUMMARY:first title"
has meeting%40example.test "BEGIN:VTIMEZONE"
has undated-1 "SUMMARY:undated original"
has series "SUMMARY:series moved"
[ "$(stored series | grep -c BEGIN:VEVENT)" -eq 2 ] || fail "override missing"
pass "events arrive, recurring event with its override"
no_mails "create"
if dav bob GET 'personal/?export' | grep -q "first title"; then fail "event reached bob"; fi
pass "nothing appears in the calendar of the internal attendee"

if [ "$entry" != "$nextcloud" ]; then
    curl -s -o /dev/null -D - -u "alice:$password" \
        "$entry/remote.php/dav/calendars/alice/feed/undated-1.ics" >"$work/headers"
    grep -qi '^etag: W/".*-gzip"' "$work/headers" || fail "the proxies did not change the ETag"
    pass "control: the proxies change the ETag header"
fi

step "Second sync"
token=$(sync_token)
stamp=20260202T000000Z
{
    series
    stale
    undated
    meeting "first title"
} | publish_feed
tool
[ "$(sync_token)" = "$token" ] || fail "the calendar was written to"
expect_log "0 uploaded, 0 deleted, 4 unchanged"
pass "nothing uploaded, with and without LAST-MODIFIED"

step "Update, restore, delete"
stored undated-1 | sed '$d' |
    sed -e 's/undated original/edited in Nextcloud/' \
        -e "s/^END:VEVENT/LAST-MODIFIED:20260303T000000Z\nEND:VEVENT/" | put undated-1
has undated-1 "SUMMARY:edited in Nextcloud"
{
    meeting "second title"
    undated
    series
} | publish_feed
tool
expect_log "2 uploaded, 1 deleted, 1 unchanged"
[ "$(sync_token)" != "$token" ] || fail "the sync token does not show writes"
has meeting%40example.test "SUMMARY:second title"
has undated-1 "SUMMARY:undated original"
has series "SUMMARY:series moved"
[ "$(status_of stale%40example.test)" = 404 ] || fail "stale event still there"
in_trash "stale%40example.test" || fail "expected the stale event in the trash bin"
has private "SUMMARY:private"
pass "changed event updated, edited event restored, stale event deleted, user event untouched"
no_mails "update and delete"

step "A deleted event comes back"
{
    meeting "second title"
    undated
    series
    stale
} | publish_feed
tool
expect_log "1 uploaded, 0 deleted"
has stale%40example.test "SUMMARY:stale"
token=$(sync_token)
tool
[ "$(sync_token)" = "$token" ] || fail "the calendar was written to"
pass "uploaded again although it was in the trash bin, then unchanged"

step "UID conflict"
event conflict "under another name" X-SYNCED:TRUE | calendar | put another-name
{
    meeting "second title"
    undated
    series
    event conflict "from the feed"
} | publish_feed
tool
expect_log "WARN.*conflict.*skipped"
expect_log "0 uploaded, 1 deleted, 3 unchanged, 1 skipped"
has another-name "SUMMARY:under another name"
[ "$(status_of conflict)" = 404 ] || fail "conflict.ics exists"
pass "reported as skipped, the rest is synced"
dav alice DELETE feed/another-name.ics >/dev/null

step "Upgrade from 1.0.1"
for uid in old-kept old-stale old-cleanup; do
    event "$uid" "$uid" X-SYNCED:TRUE "$modified" "${people[@]}" | calendar | put "$uid"
    expect_mails 2 "Invitation: $uid"
done
clear_mails
{
    meeting "second title"
    undated
    series
    event old-kept "old-kept" "$modified" "${people[@]}"
    event old-cleanup "old-cleanup" "$modified" "${people[@]}"
} | publish_feed
tool
expect_log "2 uploaded, 1 deleted"
has old-kept "X-NC-ICS-SYNC-HASH:"
[ "$(status_of old-stale)" = 404 ] || fail "old-stale still there"
no_mails "updating and deleting events of 1.0.1"
event old-cleanup "old-cleanup" X-SYNCED:TRUE "$modified" "${people[@]}" |
    calendar | dav alice PUT feed/old-cleanup.ics -H 'x-nc-scheduling: false' \
    -H 'Content-Type: text/calendar' --data-binary @- >/dev/null
has_not old-cleanup "SCHEDULE-AGENT"

step "delete-synced-events"
tool delete-synced-events
expect_log "5 deleted"
left=$(dav alice GET 'feed/?export' | tr -d '\r' | grep '^UID:')
[ "$left" = "UID:private" ] || fail "left over: $left"
pass "only the user's event is left"
no_mails "delete-synced-events"

step "Control: mail still works"
event last "last" "${people[@]}" | calendar | put last
expect_mails 2 "Invitation: last"
pass "invitation arrives"

echo "All checks passed."
