# Sovereignty

Sovereignty serves a municipal public site and a separate staff editor from one Rust binary. It stores site content, uploads, staff accounts, requests, and the replication journal in SQLite. The [municipal website survey](municipal-site-survey.md) documents the research behind the widget inventory.

## Run locally

Install Rust, Node.js, the native AWS-LC build tools (a C compiler and CMake), and the libjpeg-turbo development package with `pkg-config`. Install `jpegtran` on the server to offer JPEG optimization at upload. Use OpenSSL for the replication transport test. The built binary includes the editor, stylesheet, and PDF export font.

```bash
npm ci
npm run build
cargo build --locked
printf 'Create a bootstrap password of at least 12 characters\n'
read -r -s MUNI_BOOTSTRAP_PASSWORD
MUNI_BOOTSTRAP_PASSWORD="$MUNI_BOOTSTRAP_PASSWORD" target/debug/sovereignty
```

Open [the public site](http://127.0.0.1:3000/) and [the admin site](http://127.0.0.1:3001/). The initial account is `admin`. Set `MUNI_BOOTSTRAP_USER` to choose a different username before the first start. Later starts use the account in SQLite. The default database is `data/muni.sqlite3`. Use `sovereignty --db /path/to/town.sqlite3 serve` to choose a database file. The option also works with commands such as `status` and `backup` and overrides `MUNI_DB`.

An operator with local database access can reset an existing staff account's password and revoke its sessions. Use the database of the active primary and replace `admin` with the account's username if needed.

```bash
printf 'Choose a new password of at least 12 characters\n'
read -r -s muni_new_password
printf '%s\n' "$muni_new_password" | target/debug/sovereignty --db data/muni.sqlite3 reset-password admin
unset muni_new_password
```

In **Pages**, open Home or create a page. Add a Content widget to use the HTML editor, or add a Document Viewer to arrange a searchable archive. Save the page to a change set. Add files through **Documents**, and assign each file to one or more viewers. Submit the change set and approve it from **Change sets**. The owner can enable a separate approver in **Settings** after creating another account with approval rights.

Select **Preview site in new window** to open the working site on the admin hostname at `/changeset/<uuid>/`. Share that URL with signed-in municipal staff while the change set is open or awaiting approval. The preview reloads after saved changes. If another publication modifies an item in your draft, the admin screen prompts you to review the conflict and choose which version to keep before publishing. Choose the site's publication languages with checkboxes in **Settings**.

The admin interface offers English and Spanish. Staff select their interface language separately from the public languages. Public content, form labels, document metadata, and accessible text support language variants. Public downloads are listed at `/exports`. The public schema describes enabled widgets and collection fields.

In whole-site JSON and XML exports, each published document has an `original` download URL and a lowercase hexadecimal `sha3_512` fingerprint of its original bytes. The `assets` catalog lists each distinct file's media type, download URL, and fingerprint. In XML, catalog fingerprints appear in the `sha3-512` attribute and URLs in the `<url>` element. Resolve URLs against the export URL, then fetch and verify the files you need. A withdrawn document's URL can become unavailable. Whole-site export streams metadata from one SQLite read snapshot while staff continue publishing.

Record Viewer entries use the local date and time the event took place. Earlier entries can display the date alone. Public change history at `/trust` links to before-and-after comparisons. Collection downloads use the collection title as the filename.

Document collection PDFs use the public reader’s formatting for transcripts marked as Markdown. Headings, lists, code, tables and clickable links appear in the combined download. Original files, their fingerprints and the source transcripts in data exports remain unchanged.

## Public traffic reports

Add **Traffic** in the page editor for today’s running totals, monthly reports, daily statistics and downloads. Run `sovereignty --db data/muni.sqlite3 traffic-report > traffic.csv` for the private hourly breakdown. The site backup includes traffic. The spare gets hourly checkpoints and signed sites publish one daily report to witnesses. [Traffic reporting and failover](docs/traffic.md)

The widget names the site and separates counts by published virtual host, including downloads and document reports. Admin requests, previews and public requests with valid staff sessions are excluded. A separate public hostname receives no staff cookie and counts anonymous visits normally.

Upgrade witness readers and the spare before upgrading the primary to schema 21. Witness readers need support for audit operation 5 and its host-specific dictionary entries. The first startup imports an existing adjacent statistics file on the primary.

## Public HTTP revalidation

Clients can save the `ETag` from a public GET and send it back in `If-None-Match`. Stable public responses use `Cache-Control: private, no-cache` so browsers revalidate before reuse. After the first request, matching GETs return `304 Not Modified` and HEAD requests return headers without opening SQLite, rendering pages or reading document bytes. Neither counts as a traffic read. For a download that must match a specific version, send a strong tag in `If-Match`. A mismatch returns `412 Precondition Failed` before any requested PDF range is copied.

Each server keeps a least-recently-used index of public response headers in memory, budgeted at 8 MiB per database. Keys distinguish hosts, paths and languages. Commits invalidate the index. A filesystem metadata check on the database and its write-ahead log also detects changes from a separate publisher. Unrelated writes may cause extra revalidation. Content hashes remain stable across restarts. Weak validators for streamed calendars, sitemaps and exports can change after a write or restart, allowing downloads to stream without buffering.

Requests carrying cookies or credentials, private pages, live counters, weather, scheduled notices and month views bypass the index. An active alert with an expiration also disables reuse so an expired warning cannot linger.

## Virtual hosts

One municipality can serve several public hostnames from the same database. For example, `example.gov`, `library.example.gov` and `parks.example.gov` can each open a different page at `/`. All three share one staff editor, page library, widget data, search index and publication history. Placing the same calendar on two home pages displays the same meetings on both. Every published page remains accessible from every host.

1. Set `MUNI_PUBLIC_ORIGIN` and `MUNI_ADMIN_ORIGIN` to the external addresses. **Settings → Home page** controls the primary hostname.
2. In **Settings → Virtual hosts**, select **Create virtual host**. Enter a hostname such as `library.example.gov` and choose a page. You can create the page in the same change set. The new host inherits the public scheme and port.
3. Save to the change set, preview the host from Settings, then submit and approve. Changes to hostnames and home pages follow the same workflow. Reassign a host or remove it before withdrawing its home page.
4. Configure DNS and HTTPS for each hostname separately. The CMS does not create DNS records. See [hosting and certificates](docs/https-deployment.md#additional-public-hostnames).

### Favicons

Use **Settings → Favicon** for the primary domain. For another domain, open **Settings → Virtual hosts**, choose the host and use its own **Favicon** field. Upload a square PNG or ICO, replace it or remove it, then save, submit and approve the change set. Each host starts without an icon. An empty field omits the icon link and returns 404 at `/favicon.ico`, even when another domain has an icon.

Publication history shows the settings or virtual host change. On signed sites, the signed site snapshot binds the favicon asset ID to its MIME type, byte length and SHA3-512 digest. The witness chain carries publication events and checkpoints. Uploaded image and document bytes stay outside that chain. Witnesses opting into payload collection can download and verify the files separately. Upgrade the spare before moving the primary to schema 22.

The whole-site JSON and XML exports from any public hostname include every published host mapping under `virtual_hosts` when present. Each entry contains its `id`, `hostname` and `home` page ID. The primary page is in `settings.home`. The primary and staff origins remain deployment settings.

**Upgrade spares and witness tools before publishing the first virtual host.** On installations with public signing, each host publication or removal produces a separate event on the shared chain. A payload witness can recover all published mappings and content from any one public hostname. A chain-only witness retains the event history. See [witness setup and recovery](docs/admin-and-witness.md).

## Self-host the Sovereignty website

[The editable site and setup guide](demos/README.md#sovereignty-website) cover the landing page and nine feature pages in English, Spanish and Canadian French. After building, use `target/debug/sovereignty --db data/sovereignty.sqlite3 init-sovereignty` with a new file and a bootstrap password. The initializer publishes the site through the regular change set workflow.

## Dogpelier citizen demo

```sh
target/debug/sovereignty --db demos/dogpelier-multilingual.sqlite3 serve
```

The bundled database contains 36 pages for a fictional town of dogs, including 12 boards and committees, public services, and community programs. Meeting records, documents, and the town code are searchable in English, Spanish, and French. [Dogpelier setup and hosting](demos/README.md)

## Deployment settings

Customer deployments can serve public and admin HTTPS directly from one TLS 1.3 listener. Shared demo hosts can terminate HTTPS at nginx and forward each hostname to its own loopback listener. Use a separate certificate identity for node-to-node replication. The operator controls DNS or routing at failover. [HTTPS and automated renewal](docs/https-deployment.md)

| Setting | Purpose |
| --- | --- |
| `MUNI_DB` | SQLite file path. Give each node its own volume and path. |
| `MUNI_PUBLIC_HTTPS_BIND` | Public HTTPS address and port. Also serves admin HTTPS if a separate bind is absent. `MUNI_HTTPS_BIND` remains an alias. |
| `MUNI_ADMIN_HTTPS_BIND` | Separate native HTTPS address and port for the staff site. |
| `MUNI_PUBLIC_HTTP_BIND` | Public HTTP address and port. Set explicitly to serve HTTP alongside public HTTPS. |
| `MUNI_HTTPS_CERT_DIR` | Root directory containing a certificate generation for each native HTTPS hostname. |
| `MUNI_PUBLIC_BIND`, `MUNI_ADMIN_BIND` | Legacy public HTTP bind and local or proxy-mode admin HTTP bind. Defaults are loopback ports 3000 and 3001. |
| `MUNI_PUBLIC_ORIGIN`, `MUNI_ADMIN_ORIGIN` | Full external origins, including scheme and port where relevant. The admin origin enables secure cookies when it uses HTTPS. |
| `MUNI_PUBLIC_HTTP_ORIGIN` | Override the public HTTP origin when the external address differs from the native HTTP listener. |
| `MUNI_SESSION_KEY` | Shared hex-encoded random key of at least 32 bytes. Set it on both instances to preserve sessions after restart or promotion. |
| `MUNI_SIGNING_KEY` | Owner-only ML-DSA-87 signing key file. Follow the [one-time audit initialization procedure](docs/admin-and-witness.md#municipal-administrator) before starting a signed primary. |
| `MUNI_PUBLISHER_WITNESS_OPERATOR` | Optional public operator name for the publisher’s own witness. Set it only when running such a witness. The label makes no claim about uptime or independent observation. |
| `MUNI_ROLE` | Initial node role. Use `spare` on a blank replacement. The database stores the role after initialization. |
| `MUNI_CLUSTER` | Shared site replication identifier. |
| `MUNI_REPLICATION_BIND` | Dedicated mutual TLS listener address. |
| `MUNI_REPLICATION_CA` | PEM trust chain for replication. |
| `MUNI_REPLICATION_CERT`, `MUNI_REPLICATION_KEY` | Per-node certificate chain and private key. Use certificates with the replication hostname in the SAN and both server and client authentication usage. |
| `MUNI_REPLICATION_PEERS` | Comma-separated SHA-256 fingerprints of the permitted peer leaf certificates in DER form. |

Use a distinct trust chain per site and authorize the nodes attached to that site. Use the following command to obtain a fingerprint.

```sh
openssl x509 -in peer.pem -outform DER | openssl dgst -sha256 -r
```

### Replication and promotion

Configure the active node with `sovereignty peer https://spare-host:7443` using its existing `MUNI_DB` setting. The active application detects the change and seeds a blank spare from a consistent SQLite snapshot. It sends subsequent ordered deltas and any new original files. Run `sovereignty status` on either node to check its role, schema version, term, and checkpoint.

If the primary fails, fence it so it can no longer serve writes. On the spare run `sovereignty promote --previous-primary-fenced` and direct public and admin traffic to it. Start the replacement with a blank database and `MUNI_ROLE=spare`, authorize its replication certificate, and configure the new peer on the promoted primary. Replication now flows from the promoted machine to the replacement.

Replication is asynchronous. A committed change can be missing from the spare if the primary fails before delivery. The journal records the order of changes and source timestamps so operators can identify how far the spare caught up.

### Releases and schema migrations

Run `make release` to build an artifact after formatting and tests. Numbered SQL files in [migrations](migrations/) are embedded in the binary. Append migrations and retain the checksum of each released migration. At startup a node applies pending migrations in order, recording each version in the same transaction as its SQL.

1. Replace the spare binary and restart it.
2. Read the primary checkpoint and verify that the spare has the expected schema version and has reached at least that checkpoint.
3. Replace the primary binary and restart it. Each process uses its existing database and checkpoint.

Changes to persisted data formats require a staged rollout. Keep the upgraded spare able to apply the previous release's deltas while the primary still uses that release. Preserve compatibility with logical object envelopes when changing physical tables. An incompatible migration causes startup to fail before listeners are opened. Use `sovereignty backup /path/to/new.sqlite3` for an operator-managed restore point.

## AI and Goblin Reactor

Set a key and a model for each provider staff can select. These live in the server environment. Use a vision-capable model for image descriptions and PDF transcription. Grok transcribes PDF pages through Poppler's `pdftoppm` when it is installed.

| Provider | Environment settings |
| --- | --- |
| Codex / OpenAI Responses API | `OPENAI_API_KEY` and `MUNI_OPENAI_MODEL` |
| Claude Messages API | `ANTHROPIC_API_KEY` and `MUNI_CLAUDE_MODEL`. Set `MUNI_CLAUDE_MAX_OUTPUT_TOKENS` to tune the provider request. |
| Grok Responses API | `XAI_API_KEY` and `MUNI_GROK_MODEL` |

Authorized staff can open **AI connections → My AI connections**, sign in at the provider's console, and enter the API key and model ID for their municipal project or workspace. Sovereignty uses that employee's connection when available. Owners can configure **Municipal AI connections** to provide a shared connection. **Test connection** sends a small test request. Sovereignty calls the provider APIs with API keys. Codex and ChatGPT Work laptop sign-in is handled in the official apps. [OpenAI API keys](https://developers.openai.com/api/docs/guides/api-keys) · [Codex and Work authentication](https://learn.chatgpt.com/docs/auth) · [Claude keys](https://platform.claude.com/docs/en/get-api-key) · [Grok API quickstart](https://docs.grok.com/developers/quickstart)

Saved API keys are encrypted with AES-256-GCM. Set the same `MUNI_AI_KEY` on both nodes before saving credentials in a replicated deployment. It is a hexadecimal 32-byte key, generated with `openssl rand -hex 32`. A standalone installation creates a private `.ai-key` file next to its SQLite database. Keep that key separately with the configuration needed to restore a backup. Re-enter saved provider keys if you move from a generated local key to a new shared key.

In **AI assistant**, tell the agent what to do and select **Run agent**. The agent can inspect pages, documents, and records, then stage edits in your open change set. Its activity and review link stay visible while it works. Staff use the ordinary approval workflow to publish. AI descriptions and translations are editable drafts.

The **Requests** screen has a rich-text editor and supports multiple file attachments. Feature and technical support requests go to a public GitHub tracker after staff confirm a preview of the issue and its publicly downloadable attachments. Configure `MUNI_PUBLIC_ISSUE_REPO` as `owner/repository` and `MUNI_GITHUB_TOKEN` with permission to create issues there. Private admin requests and their attachments are available to the requester and staff with permission to manage requests.

## Document OCR and transcript corrections

In **Documents**, open **Upload** or **Edit file and accessibility** and choose **Generate a transcript**. Staff can edit the result before saving it to a change set.

- **PP-OCRv6 Medium** runs in a browser worker. It is free and starts quickly after the model loads. Run `make frontend ocr-browser-models` to build the browser files and download both pinned models, about 139 MB in total. Deploy the contents of `target/ui/ocr` with the binary. Set `MUNI_BROWSER_OCR_DIR` if using a different directory. Staff download the model from the Sovereignty server and their browser runs inference locally. [PaddleOCR browser support](https://www.paddleocr.ai/latest/en/version3.x/inference_deployment/cross_platform/browser.html)
- **PaddleOCR-VL-1.8 (0.9B)** runs on the server without a per-request fee and handles complex layouts. Install Poppler's `pdfinfo` and `pdftoppm` and set up a Python environment with `paddleocr[doc-parser]>=3.8.0,<3.9.0` and a supported inference engine. Set `MUNI_PADDLE_OCR_PYTHON` to that environment's Python executable. Optionally set `MUNI_PADDLE_OCR_DEVICE` to a Paddle device such as `cpu` or `gpu:0`. The first job can include startup and model downloads. The editor shows how many pages are queued and an estimate once pages have completed. One worker processes jobs in order. In-progress jobs and their results live in the running server process. [PaddleOCR-VL installation](https://www.paddleocr.ai/main/en/version3.x/pipeline_usage/PaddleOCR-VL.html)
- **Integrated AI** uses the configured provider and can consume the municipal AI budget. Staff can use it for difficult pages and review its output in the same transcription field.

Add a **Log in / create account** widget to a page or select **Log in / create account** as a menu destination. Readers verify their email before choosing a password. On a published document they can select **Suggest a transcript edit**. The citizen account page shows the status of each suggestion and lets the reader retract or update a pending suggestion against the latest published transcript. Staff review proposals in **Transcript suggestions**, publish changes through the ordinary change-set workflow, and mark proposals accepted or declined.

### Citizen account email

Set `MUNI_MAIL_FROM` to a sender address and `MUNI_PUBLIC_ORIGIN` to the public URL used to generate verification and password recovery links. Verification links expire after one hour and password recovery links expire after 20 minutes. A successful password reset ends the citizen's active sessions.

| Delivery | Configuration |
| --- | --- |
| Direct delivery through a local mail transfer agent | Leave `MUNI_SMTP_URL` unset. Sovereignty hands email to `/usr/sbin/sendmail`, or the sendmail-compatible program at `MUNI_SENDMAIL`. Configure the local MTA for direct MX delivery or use its relay settings. |
| Direct SMTP connection | Set `MUNI_SMTP_URL` to `smtp://mail.example.org:25` for a trusted unauthenticated SMTP server. |
| Authenticated SMTP relay | Set `MUNI_SMTP_URL` to an address such as `smtp://relay.example.org:587` or `smtps://relay.example.org:465` and provide `MUNI_SMTP_USER` and `MUNI_SMTP_PASSWORD` through the server environment. |

Network SMTP uses `curl`. The server requires TLS for remote SMTP and authenticated connections. It accepts plaintext unauthenticated SMTP on loopback for local testing.

Install Mailpit locally, for example with `brew install mailpit` on macOS. Start Mailpit in one terminal and Sovereignty in another, then use an `example.test` address in the public registration and recovery forms. View the captured email at `http://127.0.0.1:8025/`. [Mailpit installation](https://mailpit.axllent.org/docs/install/)

```sh
mailpit --listen 127.0.0.1:8025 --smtp 127.0.0.1:1025
```

```sh
MUNI_MAIL_FROM=no-reply@example.test MUNI_SMTP_URL=smtp://127.0.0.1:1025 \
  target/release/sovereignty --db demos/dogpelier-multilingual.sqlite3 serve
```

## Banner and citizen search

Add a **Banner** widget for a heading, short message, optional image, and sitewide search bar. Banners sit above the other widgets. Set a height in pixels or leave it automatic. The banner can grow to fit wrapped text, search controls, and images.

Use a **Menu** widget for navigation. Choose a list or set the grid's columns and rows. Menus can span the viewport or pack items in the center. Add optional `|` separators and flexible spacers to control grouping. A link can include an uploaded icon. HTML menu items follow the menu’s colors unless staff apply explicit formatting. Set menu colors from the town palette or enter a custom pair.

In **Add a widget**, select **Place existing widget** to show the same widget on another page. Its title, content, and collection are shared. In the link chooser, open **Widgets**, expand its type and identity, then choose the page placement the visitor should land on. Search can match the widget name and its placement page together. Each placement keeps its link when its page is renamed.

When a placement has incoming links, **Remove** lists the affected pages and offers a replacement destination. Staff can also open the affected editors in new tabs on the same change set and repair links individually. The change set can publish once its incoming widget links resolve. Existing links to a widget’s standalone page continue to resolve while the widget has a placement.

The banner search bar and the standalone **Search** widget search approved public pages, widgets, documents, and records. Document and record viewer search is scoped to the current collection. Search combines typo-tolerant keyword matching with BGE-small-en-v1.5 semantic ranking for English-language intent. It returns links to municipal content.

Structured results include the record type, public calendar or collection and localized date in the link so readers can distinguish recurring meetings. Meeting and event dates take precedence over the publication time. Undated items use the public timestamp of that revision when one exists. A collection without a title uses its page name. The excerpt uses published text, including accessible document text where available. Changing languages keeps the query and collection. Try [selectboard](https://gullinkambi-vermont.goblinreactor.com/search?q=selectboard) and [sno plowing](https://gullinkambi-vermont.goblinreactor.com/search?q=sno+plowing) in the fictional town demo.

Run `make search-model` on each application node before startup to install the pinned [BAAI BGE model](https://huggingface.co/BAAI/bge-small-en-v1.5). The download is about 133 MB. Set `MUNI_SEARCH_MODEL` to use a different directory for the same verified model files. Search runs in the Rust process on the CPU. The HTTP listeners start without waiting for the model to load. Keyword and typo matching work during model loading and indexing. If the model is missing or verification fails, the server logs the reason and continues with keyword search.

SQLite stores search entries by object type, stable object ID, and language. It stores vectors by content fingerprint and model version. Search resolves current ownership and URLs at read time. Moving documents or widgets and changing page URLs preserves their existing vectors. The background worker processes published changes and reuses the persisted cache on restart. Each hot spare builds its own cache from replicated public content.

## Blog widgets

Add a **Blog** widget in the page editor and use **Add blog post** to enter a title, date, and article. Publish the page through a change set. The widget displays the latest article with an archive on the right. Every article has its own link, and each blog provides RSS and Atom feeds for the selected language.

## Service Guide widgets

Add a **Service Guide** widget for a task such as getting a dog license. Enter the responsible office, fees, what residents need, and the steps to follow. Use **Add action** for an application, document, help page, email address, or phone number. Give each action a label that tells residents where it goes, including when different offices handle different cases.

Use **Editing language** to enter translations. Publish the guide in a change set. Find it in the destination picker under **Widgets → Service Guide** to link to a particular placement from a menu or another widget. Published guides appear in site search and in the full-site JSON and XML exports.

## Calendar views

Try [Gullinkambi, Vermont](demos/README.md#gullinkambi-vermont) for a two-year demo with seven calendars and three boards’ weekly minutes.

In **Settings → Shared calendars**, name each calendar and define the event fields they share. Save the settings to your change set. In **Records**, select the calendar and add events. In **Pages**, add a Calendar widget and check one or more entries under **Calendars to display**. A department can show its own schedule while a townwide widget merges several schedules. Both views use the same records, so an edit or cancellation appears everywhere after publication.

A calendar stays in Settings when its last widget is removed. Its events become public again when a published widget selects it. Existing widgets with their own fields or records continue to use their original data. Use a new widget for shared calendars.

Edit a Calendar widget under **Pages** and choose **Event list** or **Month** under **Default calendar view**. Save the page to a change set and publish it. Existing calendars start in list view. The default follows the shared widget across its placements.

Visitors can switch between **List** and **Month**, move to adjacent months, or use **Today** to return to the current month. The calendar uses the site's calendar time zone, falling back to the server's local zone. On small screens, select a marked date to jump to its events below the grid. Event titles open the full record. List view includes all dates and custom fields.

## Calendar subscriptions

Every Calendar widget offers a public iCalendar subscription URL. Copy **Calendar subscription (.ics)** and use **Other calendars → From URL** in Google Calendar on a computer. The app needs a publicly reachable URL. The feed suggests a minimum polling interval of three hours, and the calendar app controls when updates appear. [Google Calendar subscription help](https://support.google.com/calendar/answer/37100) · [iCalendar refresh interval](https://www.rfc-editor.org/rfc/rfc7986.html#section-5.7)

Set **Calendar time zone** in Website Settings to an IANA zone such as `America/New_York`. Sovereignty uses the host’s time zone database to compute the correct offset for each date. If the setting is blank, the app interprets the event's wall-clock time in its own local zone. Dated records without a time appear as all-day events. Undated records stay on the website.

## Municipal feeds and notifications

| Public endpoint | Contents |
| --- | --- |
| `/calendar.ics` | Published events from Calendar widgets |
| `/calendar/planning.ics` | A single calendar using its configured URL name, or the page slug if that page has one calendar |
| `/news.atom` | Current published Notice widgets |
| `/meetings.atom` | Calendar records and documents in viewers marked for the meetings feed |
| `/changes.atom` | Published change sets and emergency lifecycle changes |
| `/publications.atom` | Latest visible publications across pages, documents, records, and ordinances |
| `/alerts.atom` | Emergency alerts, updates, and all-clears |
| `/alerts/{id}.xml` | The CAP 1.2 message linked by an alert entry |
| `/alerts/active.json` | Current emergency state and revision |
| `/subscribe` | Feed links and browser push opt-in |

Add `?lang=es` or another published language to a calendar or Atom URL. Each calendar record has a stable UID and a revision sequence. Edit the existing record to reschedule a meeting. Mark **This meeting is cancelled** and publish the change to send an explicit cancellation under the same UID.

Set `MUNI_WEBSUB_HUB` to the public HTTPS URL of your WebSub hub. Sovereignty advertises the hub with each Atom topic and posts publication pings using `hub.mode=publish` and `hub.url`. The hub handles subscriber registration and delivery. Accepted topic versions are stored locally and failed pings retry. [W3C WebSub publishing](https://www.w3.org/TR/websub/#x6-publishing)

To enable background emergency notifications, generate a VAPID key and configure the server with `MUNI_WEB_PUSH_KEY` pointing at the private file and `MUNI_WEB_PUSH_CONTACT` set to a municipal `mailto:` address or HTTPS URL.

```sh
sovereignty web-push-keygen /var/lib/muni-keys/browser-push.pkcs8
```

Serve the public site over HTTPS. Residents opt in at `/subscribe`. iPhone and iPad users add the site to their Home Screen and open it from there. Keep the VAPID key stable because subscriptions bind to it. Keep the private SQLite subscription table in your protected backups and restore it for failover when you need to retain opt-ins. This table is separate from the public publication stream. [Apple Web Push requirements](https://developer.apple.com/documentation/usernotifications/sending-web-push-notifications-in-web-apps-and-browsers)

## Accessibility verification

The editor uses native controls for links, uploads, and widget movement. It provides accessible names and states for rich-text controls, status announcements, and authoring checks for headings, table headers, links, and image text alternatives. The initial implementation follows [WCAG 2.2 AA](https://www.w3.org/TR/WCAG22/), [WAI-ARIA](https://www.w3.org/TR/wai-aria-1.2/), and [ATAG 2.0](https://www.w3.org/TR/ATAG20/) as design targets. Full conformance requires manual keyboard and assistive-technology testing of the deployed pages, editor, and uploaded material.

## Ordinances and public trust

The **Ordinances** widget publishes a numbered outline. Each section, subsection, or individual provision has a stable link, an independently searchable document entry, and an export row. Citizens can read the whole collection on one page or open an inline view of the current section and its descendants. Staff edit and reorder the outline in **Ordinances**. The public site serves prebuilt `/sitemap.xml`, `/llms.txt`, and `/llmsfull.txt`. The `/trust` page shows committed changes and links to public site downloads.

See the [administrator and witness manual](docs/admin-and-witness.md) for signed publication, deployment, and offline verification. The [wire protocol](docs/public-audit-v1.md) specifies deterministic CBOR, the SHA3-512 chain, signatures, and WebSocket messages. Independent witnesses can run the included `witnessd` and inspect history with `witnessctl`.

## Layout, colors, and working metadata

Open **Design Language** to configure named text and background pairs and default fonts for the site and each widget type. Widgets can inherit their default, use a system font, or use a Google Fonts family. Visitors' browsers load the Google fonts used on the current page directly from Google and fall back to system fonts if they're unavailable. Set `MUNI_GOOGLE_FONTS_API_KEY` in the server environment to provide the full searchable Google Fonts catalog in the admin picker. The picker also accepts family names copied from Google Fonts without an API key. [Google Fonts](https://fonts.google.com/) · [Google Fonts Developer API](https://developers.google.com/fonts/docs/developer_api)

In the editor, **Text color** loads a palette pair into both color pickers. Staff can adjust either color or let the text inherit the page background. Page backgrounds are set in the page editor. The CMS uses a 4.5:1 contrast floor for styled text and selects black or white for the default text on a custom page background. [WCAG 2.2 contrast guidance](https://www.w3.org/WAI/WCAG22/Understanding/contrast-minimum.html)

The published home page lives at `/` and cannot be withdrawn. To retire it, publish a different page as home first, then withdraw the former home page in a later change set. Removing all widgets leaves the page blank. Active emergency alerts still appear.

Use **Settings** to enter the site name in each publication language and enable the optional copyright notice. Public footers include a link to Sovereignty.

Drag an image's corner to change its displayed width. Focus the corner and use the arrow keys, or activate it to enter a percentage. To make an image clickable, use the image's **Link image** button or select the image and choose **Link** in the toolbar. Give the link a label that describes its destination. Drag a table column divider or use **Column width** with the cursor in a cell. A sized image is relative to its container and follows the width of its table cell. Undo and redo work on the editor's changes. Image description and transcription remain separate. Use the description for what the image conveys and the transcription for words visible in it. Both can be provided. [WAI image guidance](https://www.w3.org/WAI/tutorials/images/complex/)

New image uploads use SHA3-512 identifiers. The upload dialog shows available disk space, including reclaimable cache space when the database and cache share a filesystem. JPEG uploads keep the selected file byte for byte by default. Select lossless optimization (`POST /api/uploads?optimize_jpeg=true`) to run `jpegtran` with metadata copying and save the resulting baseline JPEG as the original. The server hashes that result. If baseline conversion fails, staff can retry with optimization unchecked.

One background worker compresses stored JPEGs with Lepton. It keeps the JPEG itself unless the decoded bytes match the original exactly and their hash matches the asset identifier. Public downloads, audit fingerprints, and replication still use the original JPEG bytes. Responsive JPEG renditions use libjpeg-turbo’s scaled IDCT and stream scanline output. Progressive files begin emitting resized pixels once the decoder has read the scans it needs for the final image.

The on-disk image cache beside the database retains renditions and decoded Lepton originals. `MUNI_IMAGE_CACHE_BYTES` and `MUNI_IMAGE_CACHE_RESERVE_BYTES` set its budget and free-disk reserve. The defaults are 512 MiB and 128 MiB. Set the cache budget to zero to disable caching. Whole-site exports mark image download URLs with `?nocache`, which can use existing cache entries and skips adding new ones.

**Settings → Providence** keeps a private history of future working revisions, uploads, and discarded change sets. The author and staff with working-history permission can download it. When retention is disabled, discarding an unpublished change set removes its unreferenced draft uploads from active storage. Backups follow the municipality's retention policy.

**Settings → Full Editorial Provenance** sends public-content authoring activity to the signed witness log in batches. That includes keystrokes, text removed before saving, formatting changes, and staged content. The log records both activation and deactivation. Turning the policy off stops new collection. Independent witnesses can keep earlier records permanently. Think before typing and keep secrets out of public-content editors. This level requires public signing. [Witness setup and batch inspection](docs/admin-and-witness.md#editorial-provenance)

Administrators create custom roles in **Staff roles** and assign them to employees in **Settings → Staff accounts**. Permissions can target the whole site, a page and its collections, a resource type, or a specific item. [Staff roles and approvals](docs/admin-and-witness.md#staff-roles-and-approvals)
