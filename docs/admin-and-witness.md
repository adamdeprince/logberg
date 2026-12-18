# Municipal publishing and independent witnesses

## Build

Build all three tools with Node.js, Rust, and a current patched OpenSSL release with ML-DSA-87 support. Set `MUNI_OPENSSL` to the OpenSSL executable when it is outside the normal executable search path. On a deployment host link against a patched SQLite 3.54.0 or later. The bundled SQLite from the current Cargo dependency is suitable for local development with trusted files. Do not open SQLite snapshots or witness databases supplied by untrusted parties. Use the public stream to collect another municipality's history. [SQLite advisory RUSTSEC-2026-0459](https://rustsec.org/advisories/RUSTSEC-2026-0459.html)

```sh
npm ci
npm run build
pkg-config --atleast-version=3.54.0 sqlite3
LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo build --workspace --release --locked
```

## Municipal administrator

1. Choose a durable municipality UUID and create a signing key in an owner-only directory outside the public tree. Back up the key separately from public data and protect each copy. Use the same protected key for authorized promotion of a standby.
2. Set `MUNI_DB` to the municipal database and `MUNI_SIGNING_KEY` to the key path when running the following commands. Run initialization only once. Keep the printed municipality UUID, chain UUID, and fingerprint. Publish them through an independently authenticated municipal channel.
3. Launch the CMS with its normal public and staff origin and bind settings. Use the native TLS 1.3 listener for direct deployment. In nginx mode, keep the HTTP listeners private, forward WebSocket upgrades on `/audit/stream`, and honor `Cache-Control: no-store` on public content and verification requests. [HTTPS deployment](https-deployment.md)

```sh
target/release/sovereignty audit-keygen /var/lib/muni-keys/municipal.pem
target/release/sovereignty audit-init MUNICIPALITY_UUID
target/release/sovereignty serve
```

The [deployment examples](../deploy/) include a CMS systemd service, native and nginx TLS 1.3 configurations, and independently configurable systemd and launchd witness services. Set both public and admin origins in the CMS service environment. For a witness instance, set `WITNESS_URL`, `MUNICIPALITY_ID`, `CHAIN_ID`, and `KEY_FINGERPRINT` in its environment file.

For an existing site, the signed history begins at initialization. An earlier document version gains a manifest when staff publish a new version after initialization. After adding an **Ordinances** widget to a page, save the page to a change set, then open **Manage ordinance items**. Create a section, open it, and add subsections or individual provisions. Each item has its own permanent ID. Its displayed section number follows its current place in the outline. The site search and the widget's collection search use the same engine.

Set the employee's **Public attribution** in **Settings → Staff accounts** to a name or title approved for public release. The CMS snapshots this label at publication. The public history uses “Municipal staff” when no attribution was supplied, including historical merges from before this feature. Draft titles, contents, and usernames stay out of the public history.

### Staff roles and approvals

Open **Staff roles** to create a role and add permission rules. Assign it in **Settings → Staff accounts**. Choose **Administrator** for another authorized employee who needs to manage accounts and roles. The built-in Editor, Approver, and Support roles preserve their existing access. New roles start with no grants. Administrators can also grant or deny permissions for a named employee. A matching denial overrides grants from either source. Role changes take effect on the employee's next request, including during an existing session.

| Job | Example grants |
| --- | --- |
| Department editor | Edit content for the department's page and its collections. Add upload and submission permissions as needed. |
| Publishing reviewer | Review and publish for the relevant pages or record types. Review access requires permission over every item in a change set. |
| Site designer | Edit the town design palette and submit change sets. |
| Staff AI user | Enable Codex, Claude, or Grok individually. Grant editing and submission as needed. Assign AI connection management separately. |
| Support liaison | Enable public feature requests, public technical support requests, and private administrative work requests individually. |

A page scope covers the page and the documents, records, and ordinance items in its widgets. Editing or publishing a document shared between pages requires grants covering every owning page. Moving a resource checks both locations. The CMS rechecks the author's and reviewer's permissions in the publication transaction. With independent approval enabled, another employee needs publishing permission for every item being approved. Site settings and virtual hosts require a reviewer with site-wide publishing permission. Staff with site settings permission can stage virtual host changes.

**Withdraw** stages removal from public delivery and requires publication approval. The separate permanent destruction request and approval permissions are reserved for the future disposition workflow. The CMS currently retains previously published bytes. Account and role changes are recorded in the private operational journal. Public witnesses receive published changes and their signed checkpoints.

The CMS generates `/sitemap.xml`, `/llms.txt`, and `/llmsfull.txt` at startup and in the publication transaction. It serves stored fragments from SQLite. The full text uses public content and readable document text. Scheduled notices are omitted because they can change visibility with the clock. `/trust` links to the latest full-site exports and shows committed changes. A standby stays off public delivery until it is promoted.

### Emergency messages

Staff with **Manage the emergency message and activation** can publish a custom alert or activate a saved alert immediately from **Emergency**. Open **Emergency presets** to create or revise canned alerts ahead of time. **End emergency** removes the alert from the public site and records the action in public history. When audit signing is enabled, activation, revisions, and deactivation are signed as public changes.

Third-party apps can connect to the public WebSocket at `wss://example.gov/emergency/stream`. The first JSON text frame gives the current state. Subsequent frames report changes to that state. Every frame has an `active` boolean and a `revision` string or null. Active frames also include `title` and `summary` language maps and an absolute `url` for the alert. Reconnect to fetch current status after a disconnect. WebSocket ping frames provide liveness.

`/alerts.atom` lists each published revision and links to its CAP 1.2 message at `/alerts/{id}.xml`. Updating an active alert issues a CAP `Update`. Ending one issues a CAP `Cancel` and a readable all-clear. Updated and cancelled messages reference the earlier messages in the same alert. `/alerts/active.json` gives clients the current state and the active CAP link. [CAP 1.2](https://docs.oasis-open.org/emergency/cap/v1.2/CAP-v1.2-os.html)

Staff can set expiration, urgency, severity, certainty, and an affected area with an optional latitude/longitude polygon. The primary automatically issues a CAP cancellation labeled as a scheduled expiration. Staff can end an alert explicitly to issue an all-clear. CAP carries the geographic information for clients that filter by area. Browser push goes to site subscribers who opted in. [Web Push and WebSub setup](../README.md#municipal-feeds-and-notifications)

An active emergency opens automatically on the homepage. Dismissing it suppresses the popup for that revision in the same browser tab. The ribbon remains available on other pages and reopens the notice. The ribbon links to a readable `/emergency` page when JavaScript is unavailable. Active messages appear in site search, crawler files, and public exports. Previously collected witness payloads retain the notice as it appeared when published. [WAI modal dialog pattern](https://www.w3.org/WAI/ARIA/apg/patterns/dialog-modal/)

### Weather forecasts

Add a **Weather** widget, enter a five-digit geographic U.S. ZIP code, and publish the page. The CMS uses bundled coordinates from the 2026 U.S. Census ZIP Code Tabulation Area Gazetteer. A ZIP code without a geographic area needs a nearby geographic ZIP. The widget shows the National Weather Service forecast for that area and identifies the source. [2026 Census Gazetteer](https://www.census.gov/geographies/reference-files/time-series/geo/gazetteer-files.html)

The primary checks for updates up to once every 15 minutes per distinct published ZIP code. The first fetch also resolves the NWS forecast grid. The CMS honors longer upstream cache periods or retry instructions, and stores the next eligible attempt before contacting the service. An outage can leave the last available forecast visible with an update-pending notice. [National Weather Service API](https://www.weather.gov/documentation/services-web-api)

Publishing a weather widget records its configuration, including the ZIP code. Forecast refreshes create no witness events or signed checkpoints. Forecasts, grid coordinates, ETags, check times and retry schedules stay in the site's SQLite cache and are excluded from public exports and witness snapshots. The cache survives a restart and can be present in a full database backup. A witness can recover the published widget configuration but cannot reconstruct the forecast a visitor saw.

## Editorial provenance

**Providence** retains a private record of working revisions, uploads, and discarded change sets. The author and staff with permission to view working history can download those records.

**Full Editorial Provenance** appends both policy changes to the municipal witness chain. Administrators and staff with the **Enable or disable Full Editorial Provenance** permission can change the policy. While enabled, it captures keystrokes, editor changes, and staged content. Typing, deleting, undoing, and discarding can all leave a public record. Think before typing and keep passwords, secrets, and private information out of public-content editors. Turning the policy off stops new collection. Independent witnesses can retain earlier copies permanently. The editor warns when activity is waiting for delivery. A disconnected browser needs to reconnect before the policy ends to deliver any events still pending.

Upgrade the CMS, its spare, and witness tools before enabling Full Editorial Provenance. Witnesses collect editorial records with their normal chain subscription. Use `witnessctl event LOG SEQUENCE` to identify an editorial record and `witnessctl editorial LOG SEQUENCE` at part 0 to read the complete batch as JSON. Site recovery uses the previous publication checkpoint when the requested sequence belongs to an editorial batch.

## Citizen witness

Obtain the pinned identity through a separate municipal channel. Use a new witness database on personally controlled storage. Each independently operated witness needs its own database. For more than one municipality, run one process per subscription. The witness requires no citizen or CMS account.

```sh
target/release/witnessd wss://town.example.gov/audit/stream town.sqlite3 MUNICIPALITY_UUID CHAIN_UUID KEY_FINGERPRINT
target/release/witnessctl view town.sqlite3
target/release/witnessctl verify town.sqlite3
target/release/witnessctl event town.sqlite3 0
target/release/witnessctl compare town.sqlite3 independently-collected.sqlite3 10
target/release/witnessctl evidence town.sqlite3 1
```

`--once` exits after verifying the server's current head and writes a JSON status. The running daemon reconnects with delay and resumes from its last verified checkpoint. `witnessctl status` gives a text-only JSON view. The interactive viewer uses keyboard navigation and ANSI rendering. Comparison verifies both independent histories and optionally checks distinct randomly sampled positions. An authenticated shorter history is reported as lagging if its head agrees at the common sequence. A conflict has exit code 2 and includes the signed checkpoint evidence in the JSON report.

### Recover historical public site content

Upgrade witnesses before introducing daily traffic reports (operation 5). Run `witnessctl traffic town.sqlite3 > daily.csv` to verify the signed history and reconstruct daily counts without site payloads. This selects the original single-site series. For a multi-host deployment append `primary` or the virtual host UUID after the log path and before output redirection. Upgrade readers and the spare before installing schema 21 on the primary. The [traffic guide](traffic.md) covers hourly failover checkpoints and public exports.

By default a witness collects the audit records and signatures. Add `--with-payload` to also collect the signed public-site snapshot at each publication checkpoint, including original attachments. An existing witness database can switch to payload mode and collect available historical snapshots. For the systemd example set `WITNESS_OPTIONS=--with-payload` in the instance environment file. On launchd add `--with-payload` to `ProgramArguments`.

```sh
target/release/witnessd wss://town.example.gov/audit/stream town.sqlite3 MUNICIPALITY_UUID CHAIN_UUID KEY_FINGERPRINT --with-payload
target/release/witnessctl recover town.sqlite3 120 site-at-120.json
target/release/witnessctl recover town.sqlite3 2026-12-05T18:00:00Z site-at-time.json
```

Keep both the witness database and its sibling `.payloads` directory. Recovery works offline and creates a self-contained public site JSON with original files. Use a sequence for exact selection and a UTC time for the latest recorded checkpoint at or before that time. A sequence inside an atomic publication batch recovers the state from the preceding completed checkpoint. The recovery command leaves an existing output file intact.

All [virtual hosts](../README.md#virtual-hosts) serve the same chain and payloads. Upgrade the spare and witness software to recognize virtual host events before the first publication. A single payload subscription covers all hostnames. The recovery file contains the additional hostname mappings in `virtual_hosts`, the primary home page in `settings.home` and one shared set of pages and collections. Keep deployment origins, DNS and TLS configuration separately.

Payload coverage begins with the first checkpoint captured by this release. Drafts, accounts, private requests, form submissions, and operational settings are outside the snapshot. When a document, ordinance item, or record leaves public view, the CMS withholds historical snapshots that contain it and their asset URLs from future downloads. Independent witnesses that already collected those snapshots retain their copies. Recovery reports a gap if the requested checkpoint has no locally acquired payload. To move payload recovery to a different machine, move the witness database and its sibling payload directory together.

In payload mode, `witnessd` warns on stderr when a historical snapshot or original is gone from the publisher. Warnings name the checkpoint and identify the affected item or asset when known. They stay in the local witness database and appear in the payload warning count. Use `witnessctl warnings town.sqlite3` to review them as newline-delimited JSON. A warning records a recovery gap. The signed history stays verifiable, and witnessing continues through later checkpoints.

To verify without a network, download the original document and its verification JSON from its public document page. Download or collect the history with a witness until its signature coverage includes that publication, then disconnect and run the following command. The report binds the exact file bytes to that record version and the verified audit commitment.

```sh
target/release/witnessctl verify-document town.sqlite3 original.pdf verification.json
```

Transfer a verified history through the open archive format. Download `/audit/export` from the municipality or produce the same format from a witness. Supply the independently verified pin when importing.

```sh
target/release/witnessctl export town.sqlite3 > town.munaudit
target/release/witnessctl import offline.sqlite3 town.munaudit MUNICIPALITY_UUID CHAIN_UUID KEY_FINGERPRINT
```

## Backup, incident response, and migration

Keep regular CMS backups using `sovereignty backup` and use SQLite's backup operation for active witness databases. A raw copy of an active database without its committed WAL can be stale. Protect the private municipal key independently. Keep the original municipal identity, database, verified witness histories, canonical bytes, and deployment settings when leaving a host. Changing hosts does not require a new chain. Repoint witnesses to the new public endpoint after independently checking the destination and retaining their original pin.

For a suspected compromise, stop writes and fence the affected deployment. Preserve the competing logs and signed checkpoints on independently controlled storage. Inspect a restored copy offline and compare it against the highest previously verified witness position before serving it. A valid but stale signed snapshot can still represent older content. The current CMS has no automatic witness-based recovery check and does not authorize replacement keys. A real key-loss or compromise recovery must use a separately authenticated municipal decision and preserve the old history. Do not initialize a replacement chain as a routine restore step.

The existing document workflow and authorization remain in use. Retention rules, preservation holds, coordinated destruction, complete version lifecycle, signed witness receipts, quorum-gated activation, and key-transition recovery require further implementation. This build's witness checks do not certify total erasure, legal compliance, or accuracy of the published content.

## Demonstration and accessibility

Run `cargo test --workspace signed_merge_two_witnesses_and_rollback_evidence -- --nocapture`. This creates an isolated CMS database and two witness databases, publishes and signs a document, inspects the original manifest offline, resumes from a persisted checkpoint, and preserves evidence of both a rollback and a fork. It exercises the real HTTP upgrade and binary WebSocket protocol over an in-process transport. Run the daemon and terminal commands above against a loopback or TLS-protected deployment to exercise separate processes.

Set `MUNI_DEMO_OUTPUT` to an existing empty directory before running the demonstration to keep the generated original, verification JSON, portable history, and identity. Use the identity from that directory to import the history into a new witness database and run `witnessctl verify-document` completely offline.

The ordinance interface uses native forms, named controls and links, a section hierarchy, keyboard-operated breadcrumbs, and the same responsive layout as the rest of the site. The trust page and artifact downloads are standard HTML. The terminal tool offers noninteractive text output. Automated tests do not substitute for manual WCAG 2.2 AA and assistive-technology checks with municipal staff and residents. [WCAG 2.2](https://www.w3.org/TR/WCAG22/)
