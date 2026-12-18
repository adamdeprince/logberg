use std::{collections::BTreeMap, io::Write, path::Path, sync::LazyLock};

use crate::demo::{proposal, record};
use anyhow::{Context, Result};
use muni_audit_protocol::Signer;

use serde_json::json;

use crate::{
    design::ColorPair,
    model::{
        self, AccessMode, Accessibility, Document, Field, FieldType, ImageUse, Link, OrdinanceItem,
        Page, Text, Widget, WidgetBody,
    },
    store::Store,
    workflow::{self, Proposed},
};

mod civic;
mod mayor_blog;

const ORIGIN: &str = "https://dogpelier.goblinreactor.com";
const LANGUAGES: [&str; 3] = ["en", "es", "fr"];

fn welcome_palette_pair() -> ColorPair {
    // Match the municipal banner in the public stylesheet.
    ColorPair {
        name: "Dogpelier welcome green".into(),
        foreground: "#f5fff7".into(),
        background: "#132f25".into(),
    }
}

static TRANSLATIONS: LazyLock<BTreeMap<String, [String; 2]>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../demos/dogpelier-translations.json"))
        .expect("valid Dogpelier translations")
});

pub fn create(
    destination: &Path,
    staff: &str,
    password: Option<&str>,
    signer: Option<Signer>,
) -> Result<()> {
    crate::demo::create(
        destination,
        staff,
        password,
        signer,
        "Biscuit",
        ORIGIN,
        |store, staff| {
            publish_town(store, staff)?;
            civic::publish(store, staff)
        },
    )
}

fn translated(english: &str) -> Text {
    let [spanish, french] = TRANSLATIONS
        .get(english)
        .unwrap_or_else(|| panic!("Missing Dogpelier translation for {english}"));
    [
        ("en", english.to_owned()),
        ("es", spanish.clone()),
        ("fr", french.clone()),
    ]
    .into_iter()
    .map(|(lang, text)| (lang.to_owned(), text))
    .collect()
}

fn widget(title: &str, body: WidgetBody) -> Widget {
    Widget {
        placement: None,
        id: model::id(),
        title: translated(title),
        font: None,
        calendar_slug: None,
        calendar_month_view: false,
        calendar_sources: Vec::new(),
        meeting_materials: false,
        body,
    }
}

fn content(title: &str, html: &str) -> Widget {
    widget(
        title,
        WidgetBody::Content {
            html: translated(html),
            images: Vec::new(),
        },
    )
}

fn link(label: &str, target: &str) -> Link {
    Link {
        label: translated(label),
        target: target.into(),
        children: Vec::new(),
        icon: None,
    }
}

fn field(name: &str, label: &str, kind: FieldType) -> Field {
    Field {
        name: name.into(),
        label: translated(label),
        kind,
        required: true,
    }
}

fn page(id: String, slug: &str, title: &str, rows: Vec<Vec<Widget>>) -> Result<Proposed> {
    proposal(
        "page",
        id,
        Page {
            slug: slug.into(),
            title: translated(title),
            rows,
            presentation: None,
            background: None,
        },
    )
}

fn ordinance(
    widget: &str,
    id: String,
    parent: Option<&str>,
    position: i64,
    title: &str,
    html: &str,
) -> Result<Proposed> {
    proposal(
        "ordinance_item",
        id,
        OrdinanceItem {
            widget: widget.into(),
            parent: parent.map(str::to_owned),
            position,
            title: translated(title),
            html: translated(html),
        },
    )
}

struct Handout<'a> {
    title: &'a str,
    filenames: [&'a str; 3],
    date: &'a str,
    body: &'a str,
}

struct LocalizedHandout<'a> {
    title: Text,
    filenames: [String; 3],
    date: &'a str,
    body: Text,
}

fn documents(
    store: &Store,
    staff: &str,
    draft: &str,
    viewer: &str,
    handout: Handout<'_>,
) -> Result<Vec<Proposed>> {
    localized_documents(
        store,
        staff,
        draft,
        &[viewer],
        LocalizedHandout {
            title: translated(handout.title),
            filenames: handout.filenames.map(str::to_owned),
            date: handout.date,
            body: translated(handout.body),
        },
    )
}

fn localized_documents(
    store: &Store,
    staff: &str,
    draft: &str,
    viewers: &[&str],
    handout: LocalizedHandout<'_>,
) -> Result<Vec<Proposed>> {
    let ids: BTreeMap<_, _> = LANGUAGES
        .into_iter()
        .map(|lang| (lang.to_owned(), model::id()))
        .collect();
    LANGUAGES
        .into_iter()
        .zip(handout.filenames)
        .map(|(lang, filename)| {
            let mut file = tempfile::tempfile()?;
            crate::exports::text_pdf(&mut file, &handout.title[lang], lang, &handout.body[lang])?;
            let asset = store.add_asset_for_draft(
                staff,
                &mut file,
                None,
                "application/pdf",
                Some(draft),
            )?;
            let title = BTreeMap::from([(lang.into(), handout.title[lang].clone())]);
            proposal(
                "document",
                ids[lang].clone(),
                Document {
                    title: title.clone(),
                    date: handout.date.into(),
                    asset,
                    filename,
                    viewers: viewers.iter().map(|id| (*id).to_owned()).collect(),
                    accessibility: Accessibility {
                        mode: AccessMode::Checked,
                        description: title,
                        transcription: BTreeMap::from([(lang.into(), handout.body[lang].clone())]),
                    },
                    display_width: None,
                    markdown_transcripts: Default::default(),
                    language: Some(lang.into()),
                    translations: ids.clone(),
                },
            )
        })
        .collect()
}

fn publish_town(store: &Store, staff: &str) -> Result<()> {
    let draft = workflow::new_draft(store, staff, "Open the Dogpelier municipal website".into())?;
    let mut photograph = tempfile::tempfile()?;
    photograph.write_all(include_bytes!("../demos/dogpelier-town-hall.jpg"))?;
    let hero =
        store.add_asset_for_draft(staff, &mut photograph, None, "image/jpeg", Some(&draft))?;
    let mut settings = workflow::settings(&store.read()?)?;
    let home = settings
        .home
        .clone()
        .context("Bootstrap did not create a homepage")?;
    settings.name = translated("Town of Dogpelier");
    settings.languages = LANGUAGES.into_iter().map(str::to_owned).collect();
    settings.calendar_time_zone = Some("America/New_York".into());
    settings
        .design_language
        .palette
        .push(welcome_palette_pair());

    let police = widget(
        "Police blotter",
        WidgetBody::Records {
            fields: vec![
                field("category", "Incident type", FieldType::Text),
                field("location", "Location", FieldType::Text),
                field("disposition", "Disposition", FieldType::LongText),
            ],
        },
    );
    let fire = widget(
        "Fire and rescue call log",
        WidgetBody::Records {
            fields: vec![
                field("response", "Response type", FieldType::Text),
                field("location", "Location", FieldType::Text),
                field("outcome", "Outcome", FieldType::LongText),
            ],
        },
    );
    let water = widget(
        "Water service updates",
        WidgetBody::Records {
            fields: vec![
                field("area", "Service area", FieldType::Text),
                field("details", "Work performed", FieldType::LongText),
            ],
        },
    );
    let laws = widget("Dogpelier Code of Ordinances", WidgetBody::Ordinances);
    let clerk = widget("Council minutes and forms", WidgetBody::Documents);
    let meetings = widget(
        "Council calendar",
        WidgetBody::Calendar {
            fields: vec![field("place", "Location", FieldType::Text)],
        },
    );

    let mut edits = vec![proposal("settings", "site".into(), settings)?];
    for (id, title, date, category, location, outcome) in [
        (
            "DP-26-041",
            "Human at large",
            ("2026-12-04", "08:25"),
            "Human control",
            "Biscuit Square",
            "Officer Beagle found a jogger without a dog. The jogger was reunited with their terrier and given a leash reminder.",
        ),
        (
            "DP-26-040",
            "Missing tennis balls",
            ("2026-12-03", "14:10"),
            "Lost property",
            "Founders' Park",
            "Six tennis balls were recovered from beneath the stately oak. All six have been returned to the park bucket.",
        ),
        (
            "DP-26-039",
            "Unattended delivery cart",
            ("2026-12-01", "11:45"),
            "Traffic assistance",
            "Maple Street",
            "A delivery cart was moved clear of the crosswalk. The cart's wheels were sniffed and found roadworthy.",
        ),
    ] {
        let mut title = translated(title);
        for text in title.values_mut() {
            *text = format!("{id} · {text}");
        }
        edits.push(record(
            &police.id,
            title,
            date,
            [
                ("category", json!(translated(category))),
                ("location", json!(translated(location))),
                ("disposition", json!(translated(outcome))),
            ],
        )?);
    }
    for (title, date, response, location, outcome) in [
        (
            "Smoke from the biscuit bakery",
            ("2026-12-04", "07:35"),
            "Alarm investigation",
            "Biscuit Square",
            "Engine 1 found a tray of burned biscuits. The bakery aired out, and the next batch passed inspection.",
        ),
        (
            "Cat on the library roof",
            ("2026-12-02", "16:48"),
            "Ladder assistance",
            "Dogpelier Library",
            "Ladder 1 brought the cat to the ground. The cat declined to comment.",
        ),
        (
            "Hydrant access check",
            ("2026-11-28", "10:15"),
            "Fire prevention",
            "Maple Street",
            "The crew cleared leaves around the hydrant. An inspector determined the hydrant was still very popular.",
        ),
    ] {
        edits.push(record(
            &fire.id,
            translated(title),
            date,
            [
                ("response", json!(translated(response))),
                ("location", json!(translated(location))),
                ("outcome", json!(translated(outcome))),
            ],
        )?);
    }
    edits.push(record(&water.id, translated("Dog park fountain returned to service"), ("2026-12-03", "13:30"), [
        ("area", json!(translated("Founders' Park"))),
        ("details", json!(translated("The crew replaced a leaky valve and reopened the low drinking bowl and the tall human tap."))),
    ])?);
    edits.push(record(&water.id, translated("Hydrant inspection complete"), ("2026-11-29", "11:05"), [
        ("area", json!(translated("Maple Street"))),
        ("details", json!(translated("All four hydrants passed. Conducting a second sniff of the results was unanimously approved."))),
    ])?);
    edits.push(record(
        &meetings.id,
        translated("Regular meeting of the Town Council"),
        ("2027-01-14", "18:00"),
        [("place", json!(translated("Town Hall, 12 Biscuit Square")))],
    )?);

    let human_control = model::id();
    edits.push(ordinance(&laws.id, human_control.clone(), None, 1, "Human control",
        "<p>This chapter applies to humans accompanying dogs on public streets, sidewalks, and town greens.</p>")?);
    edits.push(ordinance(&laws.id, model::id(), Some(&human_control), 1, "Leashing of humans",
        "<p>A dog accompanying a human on public property shall keep the human on a leash. The leash shall be short enough to prevent the human from approaching a squirrel without permission.</p>")?);
    edits.push(ordinance(&laws.id, model::id(), Some(&human_control), 2, "Humans running at large",
        "<p>A human may not run at large in Dogpelier. A dog who finds an unaccompanied human shall help arrange a safe reunion with the dog's household. A fitted running shoe is not a form of identification.</p>")?);
    edits.push(ordinance(&laws.id, model::id(), Some(&human_control), 3, "Designated off-leash areas",
        "<p>Humans may be off leash in a posted, fenced human park when their dog remains on site and the human reliably comes when called.</p>")?);
    edits.push(ordinance(&laws.id, model::id(), None, 2, "Public drinking bowls",
        "<p>Leave town drinking bowls clear of toys and sticks. After filling a bowl, close the tap so there is water for the next dog.</p>")?);
    edits.push(ordinance(&laws.id, model::id(), None, 3, "Quiet hours",
        "<p>Between 10 p.m. and 7 a.m., households shall keep squeaky toys indoors. A single bark to announce the moon is allowed.</p>")?);

    edits.extend(documents(store, staff, &draft, &clerk.id, Handout {
        title: "Town Council minutes · December 3, 2026",
        filenames: ["council-minutes-2026-12-03.pdf", "acta-del-concejo-2026-12-03.pdf", "proces-verbal-du-conseil-2026-12-03.pdf"], date: "2026-12-04",
        body: "Dogpelier Town Council met at 6:00 p.m. at Town Hall. Clerk Biscuit recorded the minutes.\n\nThe council voted 4–0 to reopen the drinking fountain at Founders' Park after the Water Department repaired its valve.\n\nThe council referred a request for a second tennis-ball bucket to the parks committee.\n\nThe meeting adjourned at 6:42 p.m. These are fictional demonstration minutes.",
    })?);
    edits.extend(documents(store, staff, &draft, &clerk.id, Handout {
        title: "Human walking permit application",
        filenames: ["human-walking-permit.pdf", "permiso-para-pasear-humanos.pdf", "permis-de-promenade-pour-humains.pdf"], date: "2026-12-01",
        body: "Fictional demonstration form.\n\nDog's name: ______________________________\nHuman's name: ____________________________\nUsual walking route: _______________________\nDoes your human come when called? Yes / Sometimes\n\nPlease circle one. The clerk can provide the instructions in large print.",
    })?);

    edits.extend([
        page(home, "home", "Town services", vec![
            vec![widget("Welcome to Dogpelier", WidgetBody::Banner {
                text: translated("Find town services, public records, and the rules for taking your human out for a walk."),
                image: Some(ImageUse {
                    asset: hero, display_width: None, accessibility: Accessibility {
                        mode: AccessMode::Manual,
                        description: translated("A golden retriever and a beagle outside a brick town hall beneath autumn maples."),
                        transcription: Text::new(),
                    },
                }),
                height_px: None,
                search: true,
            })],
            vec![mayor_blog::widget()],
            vec![widget("Departments and public records", WidgetBody::Menu { links: vec![
                link("Police Department and blotter", "/pages/police"),
                link("Fire Department and call log", "/pages/fire"),
                link("Water Department and service updates", "/pages/water"),
                link("Town Clerk, minutes, and forms", "/pages/town-clerk"),
                link("Town code and leash laws", "/pages/town-code"),
                link("Public downloads", "/exports"),
            ].into_iter().map(model::MenuItem::Link).collect(), grid: Some(model::MenuGrid { columns: 3, rows: 2 }),
                width: None, separators: false, colors: None, button_colors: None })],
            vec![content("About Dogpelier", "<p>Dogpelier is a fictional Vermont town built to demonstrate Sovereignty from a citizen's point of view. Its departments, records, and laws are entirely imaginary.</p><p>Try searching for <a href=\"/search?q=running+at+large\">humans running at large</a>, or view the <a href=\"/trust\">town's public change history</a>.</p>")],
        ])?,
        page(model::id(), "police", "Police Department", vec![
            vec![content("Services", "<p>The Dogpelier Police Department publishes its blotter, reunites wandering humans with their dogs, and untangles traffic around the biscuit bakery.</p><p>Read the <a href=\"/pages/town-code\">town code</a> for leash requirements and off-leash areas.</p>")],
            vec![police],
        ])?,
        page(model::id(), "fire", "Fire Department", vec![
            vec![content("Volunteer fire and rescue", "<p>The Dogpelier volunteer crew staffs Engine 1 and Ladder 1 from the station on Maple Street. The public call log includes alarm investigations, fire prevention work, and the occasional roof rescue.</p>")],
            vec![fire],
        ])?,
        page(model::id(), "water", "Water Department", vec![
            vec![content("Water and hydrants", "<p>The Water Department maintains Dogpelier's taps, hydrants, and public drinking bowls. See the latest work on the town's fountains and hydrants below.</p>")],
            vec![water],
        ])?,
        page(model::id(), "town-code", "Town Code", vec![
            vec![content("Find an ordinance", "<p>Browse the chapters and sections below, or search within the town code. The Human Control chapter covers leashing, running at large, and designated off-leash areas.</p>")],
            vec![laws],
        ])?,
        page(model::id(), "town-clerk", "Town Clerk", vec![
            vec![content("Meetings and public documents", "<p>Clerk Biscuit maintains the council's public minutes and town forms. Document pages include readable text and the original PDF.</p>")],
            vec![clerk, meetings],
        ])?,
    ]);
    let revision = workflow::draft(&store.read()?, &draft)?.revision;
    workflow::save(store, staff, &draft, edits, revision)?;
    workflow::action(store, staff, &draft, "submit")?;
    workflow::action(store, staff, &draft, "approve")?;
    Ok(())
}
