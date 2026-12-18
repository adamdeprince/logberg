# Public traffic reports

In the page editor, choose **Add a widget → Traffic**, give it a title and publish the change set. The optional introduction is editable in each language. The Sovereignty homepage and Independent Audit page link to the [traffic page](http://127.0.0.1:3000/traffic.html).

The heading names the site. Once the municipality publishes virtual hosts, the heading uses the selected public hostname. Today's totals, document breakdowns, completed days and downloads cover only that host. Renaming a virtual host keeps its counts because the key is its published UUID. Removing and recreating a host with a new UUID starts a separate history.

Staff routes and previews never count. A public request carrying a valid staff session is also excluded. Staff cookies stay on their own host. Someone visiting a separate public hostname without a staff session counts like any other reader. No visitor identifier is added to connect the two hosts.

**Today so far** shows provisional counts since midnight UTC. The server renders the current totals and counts the page request once the response succeeds. An open, visible page refreshes those totals immediately and every 15 seconds using `/traffic/today.json`. The endpoint returns the UTC date and three decimal strings named `pages`, `documents` and `originals`. Reading it does not increment any counter. With JavaScript disabled, reload the page to see the latest totals.

**Document traffic** lists currently public documents, with separate columns for description views and original file reads. Select today, the last 7 or 30 days including today, or an inclusive UTC date range. Select a title for its daily counts, then a date to compare documents that day. Use **Document details** or **Original file** to open the publication. These links count as ordinary reads. The document table is a snapshot. Use **Refresh counts** for a new reading during the current day. Completed dates without a report are omitted from the timeline. Historical site totals can include documents that have since been withdrawn.

**Completed days** opens on the most recent month with published data. Select a document or file count heading to explore that period, a date for that day's breakdown, **CSV** for the daily download, or a witness sequence to inspect the final event for a signed report. Today's provisional counts stay out of those downloads and witness events until the day closes.

**Show a separate example week with fictional counts** adds a labeled, collapsible March 1997 report to illustrate the display. This is enabled on the Sovereignty demonstration site and off by default for new widgets. The example distributes the fictional totals among the visible documents for click-through demonstrations. It creates no traffic records and contributes nothing to live counts, downloads, replication checkpoints or witness statistics.

The public feed at `/exports/traffic.csv` lists nonzero daily counts by resource and action. Append `?date=2026-12-15` to select one UTC day. This feed is public even without a widget. The widget's standard CSV, JSON, XML and PDF downloads show daily site totals. Whole-site public JSON and XML include the collection when the widget is placed.

Operators can export hourly counts from the site database. Each row represents one nonzero UTC hour, UUID and action. When host-specific counts exist, the last column identifies the primary site as `primary`, a virtual host by UUID, and earlier site-wide counts as `unscoped`. The public site export at `/exports/site.json` lists current UUIDs and hostnames in `virtual_hosts`.

```sh
sovereignty --db data/muni.sqlite3 traffic-report > traffic.csv
```

| Action | What counts |
| --- | --- |
| `page` | A successful GET of a published page, including its home and language aliases |
| `document` | A successful GET of the document description page |
| `original` | A read of a published document's original file at `/documents/{id}/original` |

Aliases share the underlying resource UUID. The report counts automated clients too. It excludes HEAD, redirects, 304 responses, errors, admin previews, media URLs, historical versions, and routes outside the table. A read starts when the server prepares a successful response. It does not establish that the transfer finished or that a person read the document.

## PDF reads

A PDF viewer may request the beginning of a scan, its last few bytes, and selected pages in rapid succession. Sovereignty supports [single byte ranges](https://www.rfc-editor.org/rfc/rfc9110.html#section-14.2) on the published original. It reads only the requested slice from SQLite for a 206 response. Multipart requests fall back to the full PDF.

The first successful response starts a read. Further partial responses for that host, document and ETag on the same connection extend the read when less than 30 seconds apart. Overlapping ranges and retries count the same way. The first response determines the reporting hour even across midnight. A new full response, a changed version, a new connection or a gap of 30 seconds starts another read.

The grouping state lives only in RAM on the connection. It holds the host scope, a document UUID, its file ETag and a monotonic time. It expires after inactivity and is discarded when the connection closes. The traffic collector stores no IP addresses, user agents, browser identifiers, cookies, referrers, query strings or byte offsets.

These are estimates. A viewer that opens several connections may add reads. A reverse proxy can split one reader's requests across backend connections or share one connection between readers. Direct HTTP and native HTTPS preserve connection boundaries. Review logging separately on proxies, load balancers and hosting platforms.

## Checkpoints, witnesses and recovery

| When | What is saved | Where it goes |
| --- | --- | --- |
| Each read | In-memory hourly counter | Primary only |
| Every minute | Compressed counts in the site SQLite database | Local storage and subsequent backups |
| Hour boundary | Absolute counts for the completed hour plus new dictionary entries | Private replication journal and spare |
| Ctrl-C or Unix SIGTERM | Flush remaining counters, including a checkpoint for the partial hour | Local database and journal for subsequent delivery |
| UTC day boundary | Daily totals for each resource and action | Public downloads, widget, replication journal and signed witness chain when configured |

An orderly restart resumes the same hour. The next checkpoint replaces the earlier value for that hour. Retries use the existing journal sequence. Recovery also processes any unfinished hours or days left at shutdown. Days without any recorded traffic have no report. No automatic deletion is enabled.

Use the normal site backup and [promotion procedure](../README.md#replication-and-promotion). A hard failure with a caught-up spare can lose the open hour. Replication is asynchronous, so any additional backlog is also at risk. Monitor both checkpoints with `sovereignty status`. A clean shutdown saves the current hour locally even if the spare has not received it yet. For a signed site, ensure the promoted primary has its matching signing key.

Upgrade witness readers first, then the spare, then the primary. Schema 21 preserves dictionary positions, packed counts and signed reports. A single-site installation continues its existing series. Once a virtual host has been published, separate reporting starts for the primary site and each virtual host. Older combined counts remain available through the operator export and, where signed, through the witness. They cannot be divided reliably by hostname. Removing the last virtual host keeps the primary series separate.

Schema 20 imports an adjacent legacy `.traffic.sqlite3` file once on primary startup when the site has no traffic data yet. It leaves the old file intact. The import includes past days, which become eligible for public daily reporting and witnessing. Confirm the file belongs to the same site before the first start.

A signed daily report carries the compressed per-resource totals and new dictionary entries. A large report spans consecutive wire records under one checkpoint. Traffic events have no employee attribution and cause no site or document snapshot. Unsigned sites still publish daily totals and display a dash in the witness column. To verify a witness log and reconstruct the daily CSV independently of the server, run

```sh
witnessctl traffic town.sqlite3 > witnessed-traffic.csv
```

The command above selects the original single-site series, also called `unscoped`. On a multi-host installation run `witnessctl traffic town.sqlite3 primary` or replace `primary` with a published virtual host UUID. All hosts share the same signed chain. Only days signed on that chain appear in this file. See the [wire format](public-audit-v1.md#daily-traffic).

An append-only dictionary assigns each host, resource UUID and action a numeric position. Each UTC day holds 24 unsigned variable-length counts per position, in hour order. The writer uses one [Zstandard frame](https://www.rfc-editor.org/rfc/rfc8878.html#section-3.1) at level 3 when it saves space. Otherwise it keeps the packed bytes. This compression applies only to counts. The PDF stays byte-for-byte unchanged.

## Incremental cost of the packed hourly archive

Run `python3 scripts/benchmark-traffic.py` with Python 3.14 or newer, compression.zstd and SQLite dbstat. The benchmark adds 9,000 resources to a 1,000-resource catalog, simulates 365 days with every resource read every hour, and divides the change in allocated table and index bytes by 9,000. It checks every compression round trip. This benchmark isolates the packed archive and dictionary with synthetic counts independent of document size. The private replication journal, daily summaries, audit events, signatures and temporary journals add storage beyond these figures.

| Hourly reads per resource | Packed bytes per added action in year one | With daily Zstandard |
| --- | ---: | ---: |
| 1,000 with an extra read about 1 in 32 times | 17,568 | 651 |
| 1,000–1,015 uniformly | 17,568 | 5,725 |
| 1,024–1,279 uniformly | 17,568 | 10,818 |
| 1–64 uniformly | 8,874 | 6,652 |

These measurements use the original single-site dictionary and include about 70 bytes once per UUID and action for the dictionary and index. Schema 21 also stores the host scope in the dictionary and its index. A document with both a description page and a downloaded file has two counters. The measured range is specific to these workloads. Counts with more variation can require more storage.
