# Nextcloud ICS Sync

A simple, efficient command-line tool to synchronize a remote iCalendar (`.ics`) feed to an existing Nextcloud calendar using WebDAV and CalDAV. It keeps your Nextcloud calendar up-to-date with an external source, handling additions, updates, and deletions automatically while ignoring events not imported with this tool.

This is perfect for syncing read-only calendars from services like university schedules, public holidays, or other systems that provide an ICS link.

## Features

- **One-Way Sync**: Synchronizes events from a source ICS URL to a target Nextcloud calendar.
- **Efficient Updates**: Only uploads new or modified events (based on their content) and deletes events that are no longer in the source feed.
- **Complete Events**: Recurring events with changed occurrences, time zones, reminders and custom properties arrive as they are in the feed.
- **Several Feeds per Calendar**: Give each feed its own `FEED_ID`, and they can share a calendar.
- **No Invitations**: Organizers and attendees are kept, but Nextcloud does not send them any mail.
- **Safe on Errors**: A broken, truncated or unexpectedly empty feed never deletes events. One failing event does not stop the others. Only if Nextcloud itself becomes unavailable does the sync stop; the next run continues.
- **Parallel Operations**: Uploads and deletions are performed concurrently (with a limit) for faster synchronization, especially with large calendars.
- **Authentication Support**: Supports basic authentication for source ICS feeds that require a username and password.
- **Calendar Discovery**: Includes a utility to list all available calendar IDs for your Nextcloud user, simplifying setup.
- **Configurable Logging**: Uses `env_logger` for detailed operational insight.

## Configuration

The application is configured entirely through environment variables. You can place these in a `.env` file in the working directory (or one of its parents). With cron, change to that directory first: `cd /path/to/config && /path/to/nextcloud-ics-sync`.

| Variable                  | Required | Description                                                                                              |
| ------------------------- | :------: | -------------------------------------------------------------------------------------------------------- |
| `NEXTCLOUD_URL`           |   Yes    | The base URL of your Nextcloud instance (e.g., `https://cloud.example.com`). Redirects are not followed. |
| `NEXTCLOUD_USERNAME`      |   Yes    | Your Nextcloud username.                                                                                 |
| `NEXTCLOUD_PASSWORD`      |   Yes    | Your Nextcloud app password or user password. **An app password is highly recommended.**                 |
| `CALENDAR_ID`             |   Yes    | The ID of the target calendar in Nextcloud. See [below](#1-find-your-calendar-id) to find it.            |
| `ICS_URL`                 |   Yes    | The full URL of the source `.ics` calendar feed.                                                         |
| `ICS_USERNAME`            |    No    | The username for basic authentication on the source ICS feed, if required.                               |
| `ICS_PASSWORD`            |    No    | The password for basic authentication on the source ICS feed, if required.                               |
| `FEED_ID`                 |    No    | Name of this feed, needed if several feeds share a calendar. Letters, digits, `.`, `_` and `-`.          |
| `ALLOW_EMPTY_FEED`        |    No    | `true` lets an empty feed delete all its events. By default, this is an error.                           |
| `MAX_CONCURRENT_REQUESTS` |    No    | Maximum number of simultaneous uploads or deletions (default `4`). Lower it if your server is overloaded. |
| `RUST_LOG`                |    No    | Sets the logging level. E.g., `INFO`, `DEBUG`, `WARN`, `ERROR` (default).                                |

Every variable except `RUST_LOG` can also be read from a file, e.g. a Docker secret: set `ICS_URL_FILE=/run/secrets/ics_url` instead of `ICS_URL`. Setting both is an error.

Skipped events, for example because you have your own event with the same UID, are warnings. They are only visible with `RUST_LOG=WARN` or more.

### Example `.env` file

```

NEXTCLOUD_URL=https://nextcloud.example.com
NEXTCLOUD_USERNAME=myuser
NEXTCLOUD_PASSWORD=xxxx-xxxx-xxxx-xxxx

# Required for sync
CALENDAR_ID=work
ICS_URL=https://example.com/path/to/my/work/calendar.ics

# Optionals
RUST_LOG=INFO
ICS_USERNAME=user
ICS_PASSWORD=xxxx-xxxx-xxxx-xxxx
FEED_ID=work
```

Values with spaces need quotes.

## Usage

### 1. Find your Calendar ID

If you don't know the ID of the calendar you want to sync to, you can find it easily:

1.  Create a temporary `.env` file with your `NEXTCLOUD_*` credentials.
1.  Run the application: `./nextcloud-ics-sync fetch`
1.  The application will print a list of your available calendars and their corresponding IDs, like `Available Calendars: [personal, work]`. Subscriptions and deleted calendars are left out.
1.  Copy the desired ID into your final `.env` file as `CALENDAR_ID`.

### 2. Run the Sync

Once your `.env` file is fully configured, simply run the executable:

```sh
./nextcloud-ics-sync
```

The application will perform the sync and log its progress to the console (with `RUST_LOG=INFO`). The exit code is non-zero if anything failed. Skipped events are not failures.

If an event changes in Nextcloud during the sync, it is skipped and the next sync tries again. If Nextcloud refuses a change although the event is still the same, that is a failure: `Nextcloud refused the change although the event is still the same`. Every sync would then fail for this event, most likely because a proxy in front of Nextcloud changes the `If-Match` header.

The feed always wins: if you edit a synced event in Nextcloud, the next sync overwrites it. Your own events, including copies of synced ones, are left alone (for copies from 1.0.x, see [Upgrading](#upgrading-from-10x)).

### 3. Automation

You can run this executable on a schedule (e.g., using a **cron job** or a **systemd timer**) to keep your calendar continuously updated.

### 4. Several feeds in one calendar

Run the tool once per feed, with the same `CALENDAR_ID` and a different `FEED_ID` each. Every run only updates and deletes the events of its own feed. If an event is in two feeds, the first one keeps it.

Before you change or remove a `FEED_ID`, run `./nextcloud-ics-sync delete` with the old value. Otherwise its events stay in the calendar and are no longer updated.

## Upgrading from 1.0.x

The first sync uploads all events once more. No invitations or cancellations are sent.

Some things that used to be ignored are now errors:

- An invalid line in `.env`, such as an unquoted value with spaces.
- A `NEXTCLOUD_URL` that redirects, for example from `http` to `https`. Use the final URL.
- An empty feed, see `ALLOW_EMPTY_FEED`.

A failed upload or deletion no longer stops the sync. The rest is still done, all failures are listed at the end, and the exit code is non-zero.

Version 1.0.x marked its events only with `X-SYNCED`. Copies of such events and invitations made from them carry the same mark, so they may be treated as synced and deleted if they are not in the feed. If you have any in this calendar, set a `FEED_ID` before the first sync with the new version: events without a feed name are then never deleted.

With a `FEED_ID`, events that are still in the feed are taken over. Older events that already left the feed are not. Delete them by hand, or run `./nextcloud-ics-sync delete` once **without** `FEED_ID` after the first sync. This also deletes copies and invitations with the old mark.

## Limitations

If the calendar was shared with the sync user by someone else, Nextcloud hides private and shortens confidential events. Such events are uploaded once, but may not be updated or deleted afterwards. Use a calendar owned by the sync user to avoid this.

## Building from Source

1.  Ensure you have the Rust toolchain installed (1.85 or newer).
2.  Clone this repository.
3.  Build the release executable:
    ```sh
    cargo build --release
    ```
4.  The binary will be located at `target/release/nextcloud-ics-sync`.

## Running the Tests

```sh
cargo test
```

The end-to-end test runs against a disposable Nextcloud and mail catcher in Docker and removes them afterwards. It needs `bash` (Git Bash works on Windows) and `curl`:

```sh
bash tests/e2e/run.sh
```

## Deletion / Clean-Up

To delete all synced events execute:

```sh
./nextcloud-ics-sync delete
```

With `FEED_ID` set, this deletes the events of that feed. Without it, the events that were synced without a `FEED_ID`.
