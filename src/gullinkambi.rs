use crate::{
    demo::{proposal, record},
    design::{ColorPair, SiteFont},
    model::{
        self, AccessMode, Accessibility, Document, Field, FieldType, ImageUse, Link, MenuColors,
        MenuGrid, MenuItem, Page, Text, Widget, WidgetBody,
    },
    store::Store,
    workflow::{self, Proposed},
};
use anyhow::{Context, Result};
use chrono::{Datelike, Days, Months, NaiveDate};
use muni_audit_protocol::Signer;
use serde_json::json;
use std::{io::Write, path::Path};

const PAPER: &str = "#f8f5ec";
const NAVY: &str = "#182f49";
const RED: &str = "#983b35";
const PINE: &str = "#304f40";
const ZONE: &str = "America/New_York";

pub fn create(
    path: &Path,
    staff: &str,
    password: Option<&str>,
    signer: Option<Signer>,
) -> Result<()> {
    crate::demo::create(
        path,
        staff,
        password,
        signer,
        "Mabel Peck",
        "http://127.0.0.1:3000",
        publish,
    )
}

fn text(s: &str) -> Text {
    [("en".into(), s.into())].into()
}

fn widget(title: &str, body: WidgetBody) -> Widget {
    Widget {
        id: model::id(),
        placement: None,
        title: text(title),
        font: None,
        calendar_slug: None,
        calendar_month_view: false,
        calendar_sources: vec![],
        meeting_materials: false,
        body,
    }
}

fn calendar(slug: &str, title: &str, sources: &[String]) -> Widget {
    let mut view = widget(title, WidgetBody::Calendar { fields: vec![] });
    view.calendar_slug = Some(slug.into());
    view.calendar_month_view = true;
    view.calendar_sources = sources.to_vec();
    view
}

fn content(title: &str, body: &str) -> Widget {
    widget(
        title,
        WidgetBody::Content {
            html: text(&format!("<p>{body}</p>")),
            images: vec![],
        },
    )
}

fn menu(title: &str, color: &str, entries: &[(&str, &str)]) -> Result<Widget> {
    Ok(widget(
        title,
        WidgetBody::Menu {
            links: entries
                .iter()
                .map(|(slug, name)| {
                    MenuItem::Link(Link {
                        label: text(name),
                        target: if *slug == "home" {
                            "/".into()
                        } else {
                            format!("/pages/{slug}")
                        },
                        children: vec![],
                        icon: None,
                    })
                })
                .collect(),
            grid: Some(MenuGrid {
                columns: 3,
                rows: entries.len().div_ceil(3).try_into()?,
            }),
            width: None,
            separators: false,
            colors: None,
            button_colors: Some(MenuColors {
                foreground: PAPER.into(),
                background: color.into(),
            }),
        },
    ))
}

fn page(id: String, slug: &str, title: &str, mut widgets: Vec<Widget>) -> Result<Proposed> {
    if slug != "home" {
        let dates = if slug == "calendar" {
            ("town-events", "Town events")
        } else {
            ("calendar", "All calendars")
        };
        let archive = if slug == "minutes" {
            ("meetings", "Public meetings")
        } else {
            ("minutes", "Meeting minutes")
        };
        widgets.insert(
            0,
            menu(
                &format!("{title} · Gullinkambi, Vermont"),
                NAVY,
                &[("home", "Town green"), dates, archive],
            )?,
        );
    }
    proposal(
        "page",
        id,
        Page {
            slug: slug.into(),
            title: text(title),
            presentation: None,
            background: Some(PAPER.into()),
            rows: widgets.into_iter().map(|w| vec![w]).collect(),
        },
    )
}

#[derive(serde::Deserialize)]
struct Schedule {
    slug: String,
    weekday: String,
    name: String,
    place: String,
    time: String,
    services: String,
    chair: Option<String>,
    topics: Vec<String>,
}

fn publish(store: &Store, staff: &str) -> Result<()> {
    let draft = workflow::new_draft(
        store,
        staff,
        "Open the doors of Gullinkambi Town Hall".into(),
    )?;
    let mut settings = workflow::settings(&store.read()?)?;
    let home = settings
        .home
        .clone()
        .context("Missing bootstrap homepage")?;
    settings.name = text("Town of Gullinkambi, Vermont");
    settings.calendar_time_zone = Some(ZONE.into());
    settings
        .design_language
        .fonts
        .insert("site".into(), SiteFont::SystemSerif);
    for (name, ink) in [
        ("Green Mountains", PINE),
        ("Covered bridge", RED),
        ("Evening sky", NAVY),
    ] {
        settings.design_language.palette.push(ColorPair {
            name: name.into(),
            foreground: ink.into(),
            background: PAPER.into(),
        });
    }
    settings.calendar_fields = [
        ("place", "Location", FieldType::Text),
        ("agenda", "What to expect", FieldType::LongText),
        ("minutes", "Meeting minutes", FieldType::Link),
    ]
    .into_iter()
    .map(|(name, label, kind)| Field {
        name: name.into(),
        label: text(label),
        kind,
        required: kind != FieldType::Link,
    })
    .collect();
    let today: NaiveDate = jiff::Timestamp::now()
        .to_zoned(jiff::tz::TimeZone::get(ZONE)?)
        .date()
        .to_string()
        .parse()?;
    let start = today - Months::new(12);
    let end = today + Months::new(12);
    let schedules: Vec<Schedule> = serde_json::from_str(include_str!("../demos/gullinkambi.json"))?;
    let mut edits = Vec::new();
    let mut all = Vec::new();
    let mut meetings = Vec::new();
    let mut departments = Vec::new();
    let mut archive = widget("Weekly minutes", WidgetBody::Documents);
    archive.meeting_materials = true;
    for s in &schedules {
        anyhow::ensure!(!s.topics.is_empty(), "Missing event topics for {}", s.name);
        let day = s.weekday.parse::<chrono::Weekday>()?;
        let source = model::id();
        settings.calendars.insert(source.clone(), text(&s.name));
        all.push(source.clone());
        if s.chair.is_some() {
            meetings.push(source.clone())
        } else if s.slug != "town-events" {
            departments.push(source.clone())
        }
        let mut minutes = widget(&format!("{} minutes", s.name), WidgetBody::Documents);
        minutes.meeting_materials = true;
        let mut widgets = vec![
            content(&s.place, &s.services),
            calendar(
                &s.slug,
                &format!("{} calendar", s.name),
                std::slice::from_ref(&source),
            ),
        ];
        let dates = start
            .iter_days()
            .take_while(|d| *d <= end)
            .filter(|d| d.weekday() == day);
        for (i, date) in dates.enumerate() {
            let topic = &s.topics[i % s.topics.len()];
            let district = [
                "Rooster Hollow",
                "Lower Wattle",
                "East Egg",
                "Bantam Hill",
                "Cider Brook",
                "The Notch",
                "Upper Wattle",
            ][i % 7];
            let season = match date.month() {
                12 | 1 | 2 => {
                    "Leave skis by the door. The snowbank with the mailbox is the parking lot."
                }
                3 | 4 => {
                    "Mud season access is by the uphill door. Boots left in the road become town property."
                }
                5..=8 => "The black flies have already signed in. Please use the screen door.",
                _ => {
                    "Allow ten extra minutes for leaf peepers and another five for hens posing in the foliage."
                }
            };
            let title = if s.chair.is_some() {
                format!("{} · {topic}", s.name)
            } else {
                topic.clone()
            };
            let mut fields = vec![
                ("place", json!(s.place)),
                (
                    "agenda",
                    json!(format!(
                        "{topic}. This week’s hosts are the neighbors from {district}. {season}"
                    )),
                ),
            ];
            if let Some(chair) = &s.chair
                && date < today
            {
                let decision = [
                    "approved a two-week trial and asked for a count of participating households",
                    "sent the proposal back for two written estimates and a sketch of the site",
                    "voted to put the revised map on display in the library and invite written comments",
                    "authorized a site walk and asked the clerk to notify abutters",
                    "agreed to publish the cost breakdown before the next budget workshop",
                ][i % 5];
                let comment = [
                    "A resident asked if a flock could qualify for the carpool rate. The chair requested a head count.",
                    "The road foreman reminded everyone that the frost heave now has a better view than the scenic turnout.",
                    "The clerk read a letter suggesting a covered crosswalk. The chickens declined to explain why they needed it.",
                    "A maple producer offered to pay in syrup. The treasurer requested a liquid assets report.",
                    "A pullet from the back row asked for a shorter agenda. Her bedtime moves with the sun.",
                    "The moderator ruled that a second from the same rooster echoed off the mountains did not count.",
                ][i % 6];
                let body = format!(
                    "Gullinkambi, Vermont • {} • {date}\n\n{chair} called the meeting to order at {} in {}. Present were {chair}, Fern Leghorn, Otis Cochin, June Wyandotte and Amos Rock. Mabel Peck recorded the minutes. The previous minutes were accepted.\n\nBusiness before the board\n{topic}. The delegation from {district} presented its notes. {comment}\n\nOn a motion by Fern, seconded by Otis, the members {decision}. The motion carried {}. June will report back on {}.\n\nThe meeting adjourned after {} minutes. Filed by Mabel Peck, Town Clerk. Fictional demonstration record.",
                    s.name,
                    s.time,
                    s.place,
                    if i % 3 == 0 {
                        "4–1, Amos opposed"
                    } else {
                        "5–0"
                    },
                    date + Days::new(7),
                    32 + i % 29
                );
                let heading = format!("{} minutes · {date} · {topic}", s.name);
                let mut file = tempfile::tempfile()?;
                crate::exports::text_pdf(&mut file, &heading, "en", &body)?;
                let asset = store.add_asset_for_draft(
                    staff,
                    &mut file,
                    None,
                    "application/pdf",
                    Some(&draft),
                )?;
                let id = model::id();
                fields.push(("minutes", json!(format!("document:{id}"))));
                edits.push(proposal(
                    "document",
                    id,
                    Document {
                        title: text(&heading),
                        date: date.to_string(),
                        asset,
                        filename: format!("{}-{date}.pdf", s.slug),
                        viewers: vec![minutes.id.clone(), archive.id.clone()],
                        accessibility: Accessibility {
                            mode: AccessMode::Checked,
                            description: text(&heading),
                            transcription: text(&body),
                        },
                        display_width: None,
                        markdown_transcripts: Default::default(),
                        language: Some("en".into()),
                        translations: Default::default(),
                    },
                )?);
            }
            edits.push(record(
                &source,
                text(&title),
                (&date.to_string(), &s.time),
                fields,
            )?);
        }
        if s.slug == "town-events" {
            for year in start.year()..=end.year() {
                let town_meeting =
                    NaiveDate::from_weekday_of_month_opt(year, 3, chrono::Weekday::Tue, 1)
                        .context("Missing Town Meeting Day")?;
                for (date, time, name, place, details) in [
                    (
                        town_meeting,
                        "09:00",
                        "Town Meeting Day",
                        "School gym",
                        "Vote on the budget, hear the fence viewers’ report and settle the question of pie before lunch.",
                    ),
                    (
                        NaiveDate::from_ymd_opt(year, 7, 4).unwrap(),
                        "10:00",
                        "Fourth of July parade",
                        "Town green",
                        "Follow the Bantam Brass Band to the red bridge. The last float is a flatbed carrying the world’s widest deviled egg.",
                    ),
                    (
                        NaiveDate::from_ymd_opt(year, 10, 31).unwrap(),
                        "16:30",
                        "Haunted henhouse lantern walk",
                        "Cider Brook trailhead",
                        "Bring a lantern and a grown-up. Listen for the ghost of the last rooster to sleep past sunrise.",
                    ),
                    (
                        NaiveDate::from_ymd_opt(year, 12, 21).unwrap(),
                        "15:00",
                        "Solstice ski parade",
                        "Bantam Hill warming hut",
                        "Ski down to the common for hot cider. The smallest chicks ride in the sap sled.",
                    ),
                ] {
                    if (start..=end).contains(&date) {
                        edits.push(record(
                            &source,
                            text(name),
                            (&date.to_string(), time),
                            [("place", json!(place)), ("agenda", json!(details))],
                        )?);
                    }
                }
            }
        }
        if s.chair.is_some() {
            widgets.push(minutes)
        }
        edits.push(page(model::id(), &s.slug, &s.name, widgets)?);
    }
    let mut art = tempfile::tempfile()?;
    art.write_all(include_bytes!("../demos/gullinkambi.webp"))?;
    let asset = store.add_asset_for_draft(staff, &mut art, None, "image/webp", Some(&draft))?;
    let hero = widget(
        "Good morning, Gullinkambi",
        WidgetBody::Banner {
            text: text("We’re up with the chickens. Town Hall opens at nine."),
            search: true,
            height_px: None,
            image: Some(ImageUse {
                asset,
                display_width: Some(100),
                accessibility: Accessibility {
                    mode: AccessMode::Manual,
                    description: text(
                        "A golden rooster overlooks Town Hall, a red covered bridge and the Green Mountains.",
                    ),
                    transcription: Text::new(),
                },
            }),
        },
    );
    let boards = menu(
        "Boards and commissions",
        PINE,
        &[
            ("selectboard", "Selectboard"),
            ("planning", "Planning Commission"),
            ("water", "Water Commission"),
        ],
    )?;
    let services = menu(
        "Around town",
        NAVY,
        &[
            ("fire", "Volunteer Fire Department"),
            ("police", "Police Department"),
            ("roads", "Road Crew"),
            ("clerk", "Town Clerk"),
            ("departments", "Department calendar"),
            ("meetings", "Public meetings"),
        ],
    )?;
    let quick = menu(
        "Dates and decisions",
        RED,
        &[
            ("calendar", "All calendars"),
            ("town-events", "Parades and town events"),
            ("minutes", "Meeting minutes"),
        ],
    )?;
    edits.push(proposal("settings", "site".into(), settings)?);
    edits.extend([
        page(home, "home", "Town green", vec![hero,quick,boards,services,
        content("A word from the clerk","Gullinkambi is a fictional Vermont town. The hens govern by town meeting, the roads govern by mud season, and our only traffic light is a very patient red maple. All times are local."),
        content("Looking for a record?",r#"Who changed the minutes? Even the rooster leaves a paper trail. <a href="/trust">Check the town’s publication history and signatures.</a>"#),
        calendar("green","This month in Gullinkambi",&all)])?,
        page(model::id(),"calendar","Gullinkambi calendar",vec![content("One subscription for the whole flock",r#"Switch to List for the full two years, or search by topic. For a quieter week, try <a href="/pages/meetings">public meetings</a>, <a href="/pages/departments">department events</a> or <a href="/pages/town-events">festivals and parades</a>."#),calendar("calendar","All town dates",&all)])?,
        page(model::id(),"meetings","Public meetings",vec![content("Take a seat","All three boards welcome visitors. A raised wing gets you on the speaking list. Find the minutes on past meeting records."),calendar("meetings","Board meetings",&meetings)])?,
        page(model::id(),"departments","Department calendar",vec![content("Out in the field",r#"Meet the <a href="/pages/fire">fire volunteers</a>, <a href="/pages/police">police</a> and <a href="/pages/roads">road crew</a>. For taps and hydrants see the <a href="/pages/water">Water Commission</a>."#),calendar("departments","Workshops and open houses",&departments)])?,
        page(model::id(),"minutes","Meeting minutes",vec![content("From the clerk’s desk",r#"Search the Selectboard, Planning Commission and Water Commission files by village, motion or date. Read the text online or take a PDF home to roost. <a href="/pages/meetings">Browse meeting dates</a>."#),archive])?,
        page(model::id(),"clerk","Town Clerk",vec![content("Mabel Peck · 1 Town Green","Monday through Friday, 9 to 4. Use the ramp beside the granite steps. We keep the land records, register dogs and settle arguments about which side of a stone wall a tree grew on."),
        content("Copies and research",r#"Start with the <a href="/pages/minutes">minutes archive</a> or <a href="/exports">download town data</a>. For older ledgers bring the lot number, approximate year and a pencil. Quills are available in the lobby."#),
        content("Town meeting","On the first Tuesday in March the gym becomes our legislature. Check in by surname. Everyone named Peck should use the second table. Bring a mug for coffee and a pie for the school fundraiser.")])?,
    ]);
    let revision = workflow::draft(&store.read()?, &draft)?.revision;
    workflow::save(store, staff, &draft, edits, revision)?;
    workflow::action(store, staff, &draft, "submit")?;
    workflow::action(store, staff, &draft, "approve")?;
    Ok(())
}
