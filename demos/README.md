# Gullinkambi, Vermont

Gullinkambi is a fictional town run by chickens in the Green Mountains. The initializer creates 13 pages, two years of events centered on today and a year of searchable PDF minutes for three public bodies. To explore it with the [locally built server](../README.md#run-locally), run

```sh
test -f demos/gullinkambi.sqlite3 || target/debug/sovereignty --db demos/gullinkambi.sqlite3 init-gullinkambi
target/debug/sovereignty --db demos/gullinkambi.sqlite3 serve
```

Open [the town green](http://127.0.0.1:3000/) or try these routes.

| Route | What to try |
| --- | --- |
| `/pages/calendar` | Compare the month and list views. Look for the Fourth of July parade alongside the regular weekly schedule. |
| `/pages/meetings` | Browse the Selectboard, Planning Commission and Water Commission. Open a past meeting for its minutes. |
| `/pages/minutes` | Search for “liquid assets” to see the treasurer’s response to an offer of maple syrup. |
| `/pages/departments` | Compare the Fire Department, Police Department and Road Crew schedules. |
| `/pages/town-events` | Find the next chicken hat parade or maple creemee social. |
| `/calendar.ics` | Subscribe to every public event once, including those shown in multiple widgets. |
| `/calendar/meetings.ics` | Subscribe to just the three boards. Use `/calendar/water.ics` for water meetings alone. |

For an editable copy with dates centered on today in Vermont, run the following with a new file path. Enter a password of at least 12 characters for the local `admin` account.

```sh
read -r -s MUNI_BOOTSTRAP_PASSWORD
MUNI_BOOTSTRAP_PASSWORD="$MUNI_BOOTSTRAP_PASSWORD" target/debug/sovereignty --db data/my-gullinkambi.sqlite3 init-gullinkambi
unset MUNI_BOOTSTRAP_PASSWORD
target/debug/sovereignty --db data/my-gullinkambi.sqlite3 serve
```

Open [the staff editor](http://127.0.0.1:3001/) and follow the [calendar guide](../README.md#calendar-views). Each schedule in `gullinkambi.json` supplies a weekday, a venue and rotating topics. The generator adds seasonal notes and annual events. The town hall illustration adapts the artwork in `html/images`. Demo PDFs use a [Noto Sans](../assets/OFL-NotoSans.txt) subset made with `pyftsubset assets/NotoSans.ttf --unicodes=U+0020-007E,U+00A0-00FF,U+2010-2027 --output-file=demos/NotoSans-Latin.ttf`.

## Gullinkambi on gobble

Open the [public town site](https://gullinkambi-vermont.goblinreactor.com/)
or the [staff editor](https://admin.gullinkambi-vermont.goblinreactor.com/).
The [Gullinkambi service](../deploy/gullinkambi.service) runs its own database
under `/var/lib/gullinkambi` with a separate service user and session key.
The initial staff login is `admin` with the owner role and public attribution
“Mabel Peck”. Use **Settings → Staff accounts** to update accounts.

For initial password setup or lockout recovery, run the following from a
terminal with operator access to `gobble`. Choose at least 12 characters.

```sh
ssh -t gobble 'systemd-ask-password "New Gullinkambi admin password" | runuser -u gullinkambi -- /usr/local/bin/sovereignty --db /var/lib/gullinkambi/gullinkambi.sqlite3 reset-password admin'
```

The [nginx configuration](../deploy/gullinkambi-nginx.conf) proxies the two
HTTPS names to loopback ports 3300 and 3301. Both names use DNS-only A and
AAAA records. Certbot uses `/var/www/acme` for HTTP challenges and a single
certificate named `gullinkambi-vermont.goblinreactor.com` covering both
hosts. The [renewal hook](../deploy/gullinkambi-certbot-hook.sh) verifies
both names, updates `/etc/gullinkambi/tls` and reloads nginx.

The marketing and demo services share `/usr/local/bin/sovereignty`. Restart
both services after replacing the binary to update the bundled editor. Keep
their live databases separate and preserve them across upgrades.

# Dogpelier citizen demo

Dogpelier is an imaginary Vermont town run by dogs. The demo has 36 pages, 12 public bodies, 75 calendar and log records, and 54 downloadable PDF editions. Its public content is available in English, Spanish, and French.

The committee directory and meeting workflows draw on the official Montpelier, Vermont site. Dogpelier’s people, places, proceedings, and documents are fictional. [Montpelier boards and commissions](https://www.montpelier-vt.org/154/Boards-Commissions) · [Montpelier agendas and minutes](https://www.montpelier-vt.org/129/Agendas-Minutes)

## Run locally

Build Sovereignty using the instructions in the [project README](../README.md).

```sh
test -f demos/dogpelier-multilingual.sqlite3 || target/debug/sovereignty --db demos/dogpelier-multilingual.sqlite3 init-dogpelier
target/debug/sovereignty --db demos/dogpelier-multilingual.sqlite3 serve
```

Open the local public site and choose English, Español, or Français. Site search and the document viewer's search use the selected language. [Local Dogpelier](http://127.0.0.1:3000/)

| Route | What to try |
| --- | --- |
| `/pages/boards` | Browse the 12 public bodies, then open a committee’s meeting calendar and document viewer. |
| `/pages/town-council` | Subscribe to 26 biweekly council meetings with distinct agendas. |
| `/pages/parks-commission` | Follow the Squirrel Ridge trail proposal from the last decision to the hearing agenda. |
| `/pages/services` | Find public works updates, the permit checklist, accessibility services, or a sample town budget. |
| `/pages/community-calendar` | Browse townwide events and follow links to library and recreation calendars. |
| `/pages/public-records` | Search across committee documents and open or download the selected language edition. |
| `/pages/police` | Search the blotter for a human at large and download the police records. |
| `/pages/fire` | Browse the volunteer crew's fire and rescue calls. |
| `/pages/water` | Find the status of the drinking fountain at Founders' Park. |
| `/pages/town-code` | Open Human control and read its leash and at-large provisions inline or one subsection at a time. |
| `/pages/town-clerk` | Read the meeting minutes and open the human walking permit PDF. |
| `/trust` | See the publication history and download the current site as JSON or XML. |

The SQLite file contains the town hall illustration and separate PDF editions of meeting minutes, a hearing agenda, permits, and citizen guides. Whole-site JSON and XML exports list a download URL and SHA3-512 fingerprint for each edition.

## Subscribe to the Town Council calendar

Open `/pages/town-council` in the language you want and copy the **Calendar subscription (.ics)** link address. On a computer in Google Calendar, select the plus sign beside **Other calendars**, choose **From URL**, and paste the public HTTPS link. Google polls the feed on its own schedule. The localhost demo works for inspecting the feed in a browser, and Google needs a publicly reachable copy to subscribe. [Google Calendar subscription help](https://support.google.com/calendar/answer/37100)

The council meets at 6 p.m. Eastern every two weeks. Each event describes the agenda and links to its public record. A fresh `init-dogpelier` schedules the sequence starting on the next meeting date.

Use `/calendar.ics` for the townwide calendar or `/calendar/planning.ics` for the Planning Commission. The subscription page at `/subscribe` links to municipal feeds, including meeting materials at `/meetings.atom` and emergency updates at `/alerts.atom`.

The staff editor opens on port 3001. To choose a password for the local `admin` account, use the password reset command from the project README with `--db demos/dogpelier-multilingual.sqlite3`. [Local staff editor](http://127.0.0.1:3001/) · [Password reset](../README.md#run-locally)

## Create a fresh copy

```sh
target/debug/sovereignty --db /path/to/new-dogpelier.sqlite3 init-dogpelier
```

The initializer requires a new file. Set `MUNI_BOOTSTRAP_PASSWORD` in your shell before initialization if you want to edit that copy through the local admin site. Set `MUNI_BOOTSTRAP_USER` to choose a username other than `admin`. Use a key generated with `sovereignty audit-keygen` and set `MUNI_SIGNING_KEY` during initialization and serving if you want the demo to include signed documents and public witnessing.

## Shared-host deployment

Use the dedicated [systemd unit](../deploy/dogpelier.service) and [nginx virtual host](../deploy/dogpelier-nginx.conf) for `dogpelier.goblinreactor.com`. Install the snapshot as `/var/lib/dogpelier/dogpelier.sqlite3`, owned by the `muni` service account. The public origin uses loopback port 3100 behind nginx. The admin listener uses loopback port 3101. Only the public site is exposed by the supplied nginx configuration. Install a certificate for the public hostname, point its DNS at the demo host, and validate the nginx configuration before reloading it.

# Sovereignty website

The [Sovereignty website](https://sovereignty.goblinreactor.com/) can be initialized locally with the bundled content. The local review copy contains thirteen editable pages in three languages. The public site serves the original addresses, including `/`, `/index.html`, `/es.html`, `/fr.html` and the translated pages under `/features/`.

## Preview the local marketing edits

From the repository root, run the following commands after building the server. If a local marketing database exists, the backup command preserves its history in the preview. A fresh checkout uses the seed.

```sh
preview="$(mktemp -d)/sovereignty.sqlite3"
if test -f demos/sovereignty.sqlite3; then
  target/debug/sovereignty --db demos/sovereignty.sqlite3 backup "$preview"
else
  target/debug/sovereignty --db "$preview" init-sovereignty
fi && MUNI_ADMIN_BIND=127.0.0.1:0 target/debug/sovereignty --db "$preview" serve
```

Open [English](http://127.0.0.1:3000/), [Español](http://127.0.0.1:3000/es.html) or [Français](http://127.0.0.1:3000/fr.html). Press Ctrl+C in the serving terminal to stop. Under the initial migration price, the scope link opens a dialog. Use Escape or Close to return to the link. The printable articles also work without JavaScript.

* [English implementation scope](http://127.0.0.1:3000/features/implementation.html)
* [Alcance de la implementación](http://127.0.0.1:3000/features/implementation-es.html)
* [Portée de la mise en œuvre](http://127.0.0.1:3000/features/implementation-fr.html)

**Local review only.** The scope article and rates link in the snapshot and fresh installation seed await approval. Keep them off production, including production installation data. The public marketing site currently has eleven pages. Never copy this snapshot over a deployed site. Its history differs from the live signing chain.

## Run a working copy

[Build the server](../README.md#run-locally) with `npm ci`, `npm run build` and `cargo build --locked`. To create an editable database, use a new filename. Enter a password of at least 12 characters for the initial admin account.

```sh
read -r -s MUNI_BOOTSTRAP_PASSWORD
MUNI_BOOTSTRAP_PASSWORD="$MUNI_BOOTSTRAP_PASSWORD" target/debug/sovereignty --db data/sovereignty.sqlite3 init-sovereignty
unset MUNI_BOOTSTRAP_PASSWORD
target/debug/sovereignty --db data/sovereignty.sqlite3 serve
```

Open [the public site](http://127.0.0.1:3000/) or [the staff editor](http://127.0.0.1:3001/).

The homepage and Independent Audit page link to [Site traffic](http://127.0.0.1:3000/traffic.html). Select a date range, then a document title for its daily views and file reads. Today’s provisional counts update every 15 seconds. The archive shows completed UTC days. A separately labeled week in March 1997 uses fictional counts. Clear **Show a separate example week with fictional counts** in the widget editor to hide it. The bundled demo is unsigned. Use a configured signing identity to witness daily statistics.

The running site reads its pages, images and documents from SQLite. Edit them through the staff editor. Fresh installations use the structured pages and artwork under `demos/sovereignty/` and the manuals under `docs/`. The binary bundles the theme and fonts from `assets/sovereignty/`. Subsequent builds leave published content intact. The old `html/` directory is archival reference only.

The Sovereignty theme self-hosts [Source Serif 4](../assets/sovereignty/fonts/OFL-SourceSerif4.md) and [Noto Sans](../assets/sovereignty/fonts/OFL-NotoSans.txt) under the SIL Open Font License 1.1. The [OFL FAQ, section 2](https://openfontlicense.org/ofl-faq/) explicitly allows serving webfonts from the site's own origin. The server includes the copyright and license notices at `/assets/fonts/OFL-SourceSerif4.md` and `/assets/fonts/OFL-NotoSans.txt`. Keep both with the fonts when copying the theme. The three Source Serif files are the original [Adobe 4.005R TrueType webfonts](https://github.com/adobe-fonts/source-serif/tree/4.005R/WOFF2/TTF). Adobe reserves the name “Source” for original versions unless it grants permission. The Noto Sans webfont is a subset.

The header and footer link to [Documentation](http://127.0.0.1:3000/documentation.html), [Documentación](http://127.0.0.1:3000/documentation-es.html) or [Documentation en français](http://127.0.0.1:3000/documentation-fr.html). The former audit article bookmark at `#documents` points readers to the new page. The footer also links to [independent witnesses](http://127.0.0.1:3000/features/independent-audit.html), [public change history](http://127.0.0.1:3000/trust) and [site downloads](http://127.0.0.1:3000/exports). The three English manuals are searchable CMS documents with PDF downloads. Replace them in **Documents** when publishing revisions. The bundled database has public change history. Signed checkpoints require [a signing identity](../docs/admin-and-witness.md).

All three manuals opt their English transcripts into Markdown rendering through `markdown_transcripts.en` on the document. The map resolves repository-relative links to public URLs. The renderer uses the content editor’s headings, paragraphs, links, lists, tables and code formatting. Unsupported markup falls back to the full escaped source. Other transcripts remain plain text. For an existing site, move the existing viewer with its ID intact and publish the pages and document fields together. Resolve the witness guide’s HTTPS link to that site’s document ID. Keep the existing PDFs and publication history. The [formatted protocol](http://127.0.0.1:3000/trust/protocol.html) follows the running software, while `/trust/protocol` continues to serve the original Markdown.

## Edit the site

* In **Pages**, open **Page template and public addresses**. Choose a landing page, article or municipal template. Set the description and URL for each editing language. Custom paths use lowercase words and hyphens and end in `.html`.
* Use **Add a widget** to create a layout from a preset. Expand individual blocks to edit text, links, images and nested sections. Under **Appearance and accessibility**, set a section anchor, style or column proportions. For example, `2 1` gives the first of two columns twice the width on wide screens. Put a **Widget** block inside a column to place an existing calendar or another widget from that page.
* **Page region** places a layout in the header, main content or after the main content. **Place existing widget** reuses a definition across pages. The homepage and articles have distinct navigation. The articles share their header, and all pages share the contact section, landscape and footer. Review the affected pages in the change set before approval.
* In **Design Language**, choose the Sovereignty theme to use the bundled typefaces, colors and print styles. The municipal theme remains the default for new sites.

## Verify and deploy

Run `node scripts/check-sovereignty.mjs http://127.0.0.1:3000` against an unedited copy from the repository root. Set `CHROME` to the browser executable if needed. The check visits all 39 editions at four viewport widths, checks the shared footer and document links, and exercises print layouts and the highlights dialog. Set `SCREENSHOT_DIR` to an existing directory to save public screenshots and PDFs of the dialog and standalone article in each language. Set `TOWN_ORIGIN` to the public origin of a running Gullinkambi demo to exercise both example searches and their links with scripting disabled. The check also tests the implementation dialog at 320, 390 and 1440 pixels, including keyboard focus, scrolling, closing, reopening and direct links.

For hosting, set `MUNI_PUBLIC_ORIGIN=https://sovereignty.goblinreactor.com` and configure the staff origin and listeners using the [deployment settings](../README.md#deployment-settings) and [HTTPS guide](../docs/https-deployment.md). Keep the working database and backups on persistent storage. Initializing a local copy makes no DNS or hosting changes.
