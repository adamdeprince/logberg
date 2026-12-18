use std::collections::BTreeMap;

use anyhow::{Context, Result, ensure};
use chrono::{Days, NaiveDate};
use serde::Deserialize;
use serde_json::json;

use super::{
    LANGUAGES, LocalizedHandout, Proposed, Store, Text, Widget, WidgetBody, field,
    localized_documents, model, proposal, record, workflow,
};
use crate::{
    model::{FieldType, Link, MenuColors, MenuGrid, MenuItem, MenuWidth, Page},
    public::esc,
    store,
};

type Localized = [String; 3];

#[derive(Deserialize)]
struct CivicData {
    boards: Vec<Board>,
    services: Vec<Area>,
    community: Vec<Area>,
}

#[derive(Deserialize)]
struct Board {
    slug: String,
    title: Localized,
    purpose: Localized,
    topic: Localized,
    decision: Localized,
    previous: String,
    upcoming: String,
    time: String,
    related: Vec<String>,
}

#[derive(Deserialize)]
struct Area {
    slug: String,
    title: Localized,
    body: Localized,
    related: Vec<String>,
    #[serde(default)]
    updates: Vec<Update>,
    #[serde(default)]
    calendar: bool,
    document: Option<AreaDocument>,
}

#[derive(Deserialize)]
struct Update {
    title: Localized,
    date: String,
    time: String,
    detail: Localized,
}

#[derive(Deserialize)]
struct AreaDocument {
    title: Localized,
    body: Localized,
    date: String,
}

#[derive(Deserialize)]
struct CouncilAgenda {
    title: Localized,
    items: Localized,
}

fn town_hall() -> Text {
    text([
        "Town Hall, 12 Biscuit Square",
        "Ayuntamiento, 12 Plaza de la Galleta",
        "Hôtel de ville, 12 place du Biscuit",
    ])
}

fn council_calendar_title() -> Text {
    text([
        "Town Council calendar",
        "Calendario del Concejo Municipal",
        "Calendrier du conseil municipal",
    ])
}

fn council_agenda_label() -> Text {
    text(["Agenda", "Orden del día", "Ordre du jour"])
}

fn dogpelier_today() -> Result<NaiveDate> {
    let zone = jiff::tz::TimeZone::get("America/New_York")?;
    Ok(jiff::Timestamp::now()
        .to_zoned(zone)
        .date()
        .to_string()
        .parse()?)
}

fn council_records(widget: &str, today: NaiveDate) -> Result<Vec<Proposed>> {
    const FORTNIGHT: u64 = 14;
    let agendas: Vec<CouncilAgenda> =
        serde_json::from_str(include_str!("../../demos/dogpelier-council-agendas.json"))?;
    let anchor = NaiveDate::from_ymd_opt(2026, 12, 3).expect("fictional first council meeting");
    let elapsed = today
        .signed_duration_since(anchor)
        .num_days()
        .rem_euclid(FORTNIGHT as i64);
    let mut dates = today
        .checked_add_days(Days::new(FORTNIGHT - elapsed as u64))
        .context("Council schedule is out of range")?;
    let location = town_hall();
    let body = text(["Town Council", "Concejo Municipal", "Conseil municipal"]);
    let mut meetings = Vec::new();
    for agenda in agendas {
        let title = local(&agenda.title)
            .into_iter()
            .map(|(lang, subject)| (lang.clone(), format!("{} · {subject}", body[&lang])))
            .collect();
        meetings.push(record(
            widget,
            title,
            (&dates.to_string(), "18:00"),
            [
                ("place", json!(&location)),
                ("topic", json!(local(&agenda.items))),
            ],
        )?);
        dates = dates
            .checked_add_days(Days::new(FORTNIGHT))
            .context("Council schedule is out of range")?;
    }
    Ok(meetings)
}

fn text(values: [&str; 3]) -> Text {
    LANGUAGES
        .into_iter()
        .zip(values)
        .map(|(language, value)| (language.into(), value.into()))
        .collect()
}

fn local(values: &Localized) -> Text {
    text(values.each_ref().map(String::as_str))
}

fn widget(title: Text, body: WidgetBody) -> Widget {
    Widget {
        placement: None,
        id: model::id(),
        title,
        font: None,
        calendar_slug: None,
        calendar_month_view: false,
        calendar_sources: Vec::new(),
        meeting_materials: false,
        body,
    }
}

fn content(title: Text, body: &Localized) -> Widget {
    let html = LANGUAGES
        .into_iter()
        .zip(body)
        .map(|(language, value)| {
            let paragraphs = value
                .split("\n\n")
                .map(|paragraph| format!("<p>{}</p>", esc(paragraph)))
                .collect::<String>();
            (language.to_owned(), paragraphs)
        })
        .collect();
    widget(
        title,
        WidgetBody::Content {
            html,
            images: Vec::new(),
        },
    )
}

fn page(slug: &str, title: Text, rows: Vec<Vec<Widget>>) -> Result<Proposed> {
    proposal(
        "page",
        model::id(),
        Page {
            slug: slug.into(),
            title,
            rows,
            presentation: None,
            background: None,
        },
    )
}

fn link(label: Text, target: String) -> MenuItem {
    MenuItem::Link(Link {
        label,
        target,
        children: Vec::new(),
        icon: None,
    })
}

struct Directory(BTreeMap<String, Text>);

impl Directory {
    fn link(&self, slug: &str) -> Result<MenuItem> {
        let label = self
            .0
            .get(slug)
            .with_context(|| format!("Unknown Dogpelier page {slug}"))?;
        let target = if slug == "home" {
            "/".into()
        } else {
            format!("/pages/{slug}")
        };
        Ok(link(label.clone(), target))
    }

    fn menu<'a>(
        &self,
        title: Text,
        slugs: impl IntoIterator<Item = &'a str>,
        columns: u32,
    ) -> Result<Widget> {
        let links = slugs
            .into_iter()
            .map(|slug| self.link(slug))
            .collect::<Result<Vec<_>>>()?;
        let count =
            u32::try_from(links.len()).context("Dogpelier menu has too many links for a grid")?;
        Ok(widget(
            title,
            WidgetBody::Menu {
                links,
                grid: Some(MenuGrid {
                    columns,
                    rows: count.div_ceil(columns).max(1),
                }),
                width: Some(MenuWidth::Centered),
                separators: false,
                colors: None,
                button_colors: None,
            },
        ))
    }

    fn navigation(&self, section: &str, related: &[String]) -> Result<Widget> {
        self.menu(
            text([
                "Explore Dogpelier",
                "Explorar Dogpelier",
                "Explorer Dogpelier",
            ]),
            ["home", section]
                .into_iter()
                .chain(related.iter().map(String::as_str)),
            3,
        )
    }
}

struct Publication<'a> {
    store: &'a Store,
    staff: &'a str,
    draft: &'a str,
    archive: &'a str,
    edits: Vec<Proposed>,
}

impl Publication<'_> {
    fn handout(
        &mut self,
        slug: &str,
        viewer: &str,
        title: Text,
        body: Text,
        date: &str,
    ) -> Result<()> {
        let filenames = LANGUAGES.map(|lang| format!("{slug}-{lang}.pdf"));
        self.edits.extend(localized_documents(
            self.store,
            self.staff,
            self.draft,
            &[viewer, self.archive],
            LocalizedHandout {
                title,
                filenames,
                date,
                body,
            },
        )?);
        Ok(())
    }

    fn board(&mut self, directory: &Directory, board: &Board) -> Result<()> {
        let town_hall = town_hall();
        let council = board.slug == "town-council";
        let mut meetings = widget(
            if council {
                council_calendar_title()
            } else {
                text([
                    "Meeting calendar",
                    "Calendario de reuniones",
                    "Calendrier des réunions",
                ])
            },
            WidgetBody::Calendar {
                fields: vec![
                    field("place", "Location", FieldType::Text),
                    civic_field(
                        "topic",
                        if council {
                            council_agenda_label()
                        } else {
                            text(["Discussion", "Tema", "Sujet"])
                        },
                    ),
                ],
            },
        );
        meetings.calendar_slug = Some(
            match board.slug.as_str() {
                "planning-commission" => "planning",
                slug => slug,
            }
            .into(),
        );
        let mut documents = widget(
            text([
                "Agendas and minutes",
                "Órdenes del día y actas",
                "Ordres du jour et procès-verbaux",
            ]),
            WidgetBody::Documents,
        );
        documents.meeting_materials = true;
        let meeting = |title, date: &str| {
            record(
                &meetings.id,
                title,
                (date, &board.time),
                [
                    ("place", json!(&town_hall)),
                    ("topic", json!(local(&board.topic))),
                ],
            )
        };
        self.edits.push(meeting(
            text(["Previous meeting", "Reunión anterior", "Séance précédente"]),
            &board.previous,
        )?);
        if council {
            self.edits
                .extend(council_records(&meetings.id, dogpelier_today()?)?);
        } else {
            self.edits.push(meeting(
                text(["Public meeting", "Reunión pública", "Séance publique"]),
                &board.upcoming,
            )?);
        }
        let minutes_title = text([
            "Approved minutes",
            "Acta aprobada",
            "Procès-verbal approuvé",
        ]);
        let minutes = LANGUAGES
            .into_iter()
            .enumerate()
            .map(|(index, lang)| {
                (
                    lang.to_owned(),
                    format!(
                        "{}\n{} · {}\n\n{}\n\n{}",
                        board.title[index],
                        board.previous,
                        board.time,
                        board.topic[index],
                        board.decision[index]
                    ),
                )
            })
            .collect();
        self.handout(
            &format!("{}-minutes-{}", board.slug, board.previous),
            &documents.id,
            LANGUAGES
                .into_iter()
                .enumerate()
                .map(|(index, lang)| {
                    (
                        lang.to_owned(),
                        format!("{} · {}", board.title[index], minutes_title[lang]),
                    )
                })
                .collect(),
            minutes,
            &board.previous,
        )?;

        if board.slug == "parks-commission" {
            let title = text([
                "Trail access hearing agenda",
                "Orden del día de la audiencia sobre los senderos",
                "Ordre du jour de l’audience sur l’accès aux sentiers",
            ]);
            let body = text([
                "Open the trail access hearing. Review the pilot on Squirrel Ridge, including the quiet loop and leash-reminder signs. Hear public comments before recommending the spring trail rules to the Town Council.",
                "Abrir la audiencia sobre el acceso a los senderos. Revisar la prueba de la Loma de las Ardillas, incluido el circuito tranquilo y los carteles sobre las correas. Escuchar al público antes de recomendar al Concejo las reglas de primavera.",
                "Ouvrir l’audience sur l’accès aux sentiers. Examiner le projet pilote de la crête des Écureuils, dont la boucle calme et les panneaux de rappel sur les laisses. Entendre le public avant de recommander au conseil les règles du printemps.",
            ]);
            self.handout(
                "parks-trail-access-hearing-agenda",
                &documents.id,
                title,
                body,
                &board.previous,
            )?;
        }

        let participation = widget(
            text([
                "Attend or comment",
                "Asistir o enviar comentarios",
                "Assister ou transmettre un commentaire",
            ]),
            WidgetBody::Contact {
                text: text([
                    "Meetings are open to dogs and their humans. Ask Clerk Biscuit for an accessible format or to have a written comment included in the meeting materials.",
                    "Las reuniones están abiertas a perros y humanos. Pide a la secretaria Biscuit un formato accesible o solicita que se incluya un comentario escrito en la documentación de la reunión.",
                    "Les séances sont ouvertes aux chiens et à leurs humains. Demandez à la greffière Biscuit un format accessible ou l’ajout d’un commentaire écrit au dossier de la séance.",
                ]),
                links: vec![Link {
                    label: text([
                        "Email the clerk",
                        "Escribir a la secretaría",
                        "Écrire au greffe",
                    ]),
                    target: "mailto:clerk@dogpelier.example".into(),
                    children: Vec::new(),
                    icon: None,
                }],
            },
        );
        self.edits.push(page(
            &board.slug,
            local(&board.title),
            vec![
                vec![directory.navigation("boards", &board.related)?],
                vec![
                    content(
                        text([
                            "What this body does",
                            "Funciones del organismo",
                            "Rôle de l’organisme",
                        ]),
                        &board.purpose,
                    ),
                    participation,
                ],
                vec![meetings, documents],
            ],
        )?);
        Ok(())
    }

    fn area(
        &mut self,
        directory: &Directory,
        section: &str,
        area: &Area,
        archive: &Widget,
    ) -> Result<()> {
        let mut rows = vec![
            vec![directory.navigation(section, &area.related)?],
            vec![content(local(&area.title), &area.body)],
        ];
        if !area.updates.is_empty() {
            let fields = vec![civic_field(
                "detail",
                text(["Details", "Detalles", "Détails"]),
            )];
            let activity = if area.calendar {
                widget(
                    text([
                        "Upcoming activities",
                        "Próximas actividades",
                        "Prochaines activités",
                    ]),
                    WidgetBody::Calendar { fields },
                )
            } else {
                widget(
                    text(["Recent updates", "Novedades", "Dernières nouvelles"]),
                    WidgetBody::Records { fields },
                )
            };
            for update in &area.updates {
                self.edits.push(record(
                    &activity.id,
                    local(&update.title),
                    (&update.date, &update.time),
                    [("detail", json!(local(&update.detail)))],
                )?);
            }
            rows.push(vec![activity]);
        }
        if let Some(doc) = &area.document {
            let viewer = widget(
                text([
                    "Forms and handouts",
                    "Formularios y guías",
                    "Formulaires et guides",
                ]),
                WidgetBody::Documents,
            );
            self.handout(
                &area.slug,
                &viewer.id,
                local(&doc.title),
                local(&doc.body),
                &doc.date,
            )?;
            rows.push(vec![viewer]);
        }
        if area.slug == "public-records" {
            rows.push(vec![archive.clone()]);
        }
        self.edits.push(page(&area.slug, local(&area.title), rows)?);
        Ok(())
    }
}

fn civic_field(name: &str, label: Text) -> model::Field {
    model::Field {
        name: name.into(),
        label,
        kind: FieldType::LongText,
        required: true,
    }
}

pub(super) fn publish(store: &Store, staff: &str) -> Result<()> {
    let data: CivicData = serde_json::from_str(include_str!("../../demos/dogpelier-civic.json"))?;
    let archive = widget(
        text([
            "Civic document archive",
            "Archivo de documentos municipales",
            "Archives des documents municipaux",
        ]),
        WidgetBody::Documents,
    );
    let mut directory = BTreeMap::from([
        (
            "boards".into(),
            text([
                "Boards and committees",
                "Juntas y comités",
                "Commissions et comités",
            ]),
        ),
        (
            "services".into(),
            text([
                "Services and departments",
                "Servicios y departamentos",
                "Services et directions de la Ville",
            ]),
        ),
        (
            "community".into(),
            text([
                "Community and places",
                "Comunidad y lugares",
                "Vie locale et lieux publics",
            ]),
        ),
    ]);
    let (home, pages) = {
        let conn = store.read()?;
        let home = workflow::settings(&conn)?
            .home
            .context("Dogpelier needs a home page")?;
        let pages = store::list(&conn, "page")?
            .into_iter()
            .map(|existing| {
                Ok((
                    existing.id,
                    existing.revision,
                    model::decode::<Page>(existing.value, "page")?,
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        (home, pages)
    };
    for (_, _, page) in &pages {
        ensure!(
            directory
                .insert(page.slug.clone(), page.title.clone())
                .is_none(),
            "Dogpelier already has a civic directory"
        );
    }
    for (slug, title) in data
        .boards
        .iter()
        .map(|board| (&board.slug, &board.title))
        .chain(
            data.services
                .iter()
                .chain(&data.community)
                .map(|area| (&area.slug, &area.title)),
        )
    {
        ensure!(
            directory.insert(slug.clone(), local(title)).is_none(),
            "Duplicate Dogpelier page {slug}"
        );
    }
    let directory = Directory(directory);
    let draft = workflow::new_draft(
        store,
        staff,
        "Add Dogpelier boards, public services, and community guides".into(),
    )?;
    let mut publication = Publication {
        store,
        staff,
        draft: &draft,
        archive: &archive.id,
        edits: Vec::new(),
    };
    for board in &data.boards {
        publication.board(&directory, board)?;
    }
    for (section, areas) in [("services", &data.services), ("community", &data.community)] {
        for area in areas {
            publication.area(&directory, section, area, &archive)?;
        }
    }

    let directories = [
        (
            "boards",
            data.boards
                .iter()
                .map(|board| board.slug.as_str())
                .collect::<Vec<_>>(),
            [
                "Find a public body, open its meeting calendar, or download its records. The volunteer page lists ways to participate.",
                "Busca un organismo, abre su calendario o descarga sus documentos. La página de voluntariado indica cómo participar.",
                "Trouvez un organisme, consultez son calendrier ou téléchargez ses documents. La page du bénévolat explique comment participer.",
            ],
        ),
        (
            "services",
            ["police", "fire", "water", "town-clerk", "town-code"]
                .into_iter()
                .chain(data.services.iter().map(|area| area.slug.as_str()))
                .collect(),
            [
                "Find staff, public services, forms, and municipal records. Dogpelier is fictional and its guides are for demonstration.",
                "Encuentra al personal, los servicios, los formularios y los documentos municipales. Dogpelier es ficticio y sus guías son demostrativas.",
                "Trouvez les services, les contacts, les formulaires et les documents municipaux. Dogpelier est fictif et ses guides servent de démonstration.",
            ],
        ),
        (
            "community",
            data.community
                .iter()
                .map(|area| area.slug.as_str())
                .collect(),
            [
                "Plan a visit, find a park or library activity, or sign up to lend a paw. Humans are welcome with a dog.",
                "Planea una visita, encuentra una actividad en el parque o la biblioteca, o apúntate para echar una pata. Los humanos son bienvenidos con un perro.",
                "Préparez une visite, choisissez une activité au parc ou à la bibliothèque, ou proposez un coup de patte. Les humains accompagnés d’un chien sont les bienvenus.",
            ],
        ),
    ];
    for (slug, children, intro) in directories {
        let title = directory.0[slug].clone();
        let children = if slug == "boards" {
            children
                .into_iter()
                .chain(["volunteer", "public-records"])
                .collect()
        } else {
            children
        };
        publication.edits.push(page(
            slug,
            title.clone(),
            vec![
                vec![
                    directory.menu(
                        text([
                            "Town directories",
                            "Directorios municipales",
                            "Répertoires municipaux",
                        ]),
                        ["home", "boards", "services", "community"]
                            .into_iter()
                            .filter(|item| *item != slug),
                        3,
                    )?,
                ],
                vec![content(title.clone(), &intro.map(str::to_owned))],
                vec![directory.menu(title, children, 3)?],
            ],
        )?);
    }

    for (id, revision, mut page) in pages {
        if id == home {
            for widget in page.rows.iter_mut().flatten() {
                if let WidgetBody::Banner {
                    search, height_px, ..
                } = &mut widget.body
                {
                    *search = true;
                    *height_px = std::num::NonZeroU32::new(275);
                }
            }
            let index = page
                .rows
                .iter()
                .take_while(|row| {
                    row.iter()
                        .all(|widget| matches!(&widget.body, WidgetBody::Banner { .. }))
                })
                .count();
            let mut menu = directory.menu(
                text([
                    "Find a town service",
                    "Buscar un servicio municipal",
                    "Trouver un service municipal",
                ]),
                [
                    "boards",
                    "services",
                    "community",
                    "community-calendar",
                    "permits",
                    "public-records",
                ],
                3,
            )?;
            if let WidgetBody::Menu {
                colors,
                button_colors,
                ..
            } = &mut menu.body
            {
                let welcome = super::welcome_palette_pair();
                *colors = Some(MenuColors {
                    foreground: "#000000".into(),
                    background: crate::design::PAPER.into(),
                });
                *button_colors = Some(MenuColors {
                    foreground: welcome.foreground,
                    background: welcome.background,
                });
            }
            page.rows.insert(index, vec![menu]);
        } else {
            let links = ["home", "services", "boards"]
                .into_iter()
                .chain((page.slug == "town-clerk").then_some("town-council"));
            page.rows.push(vec![directory.menu(
                text([
                    "Explore Dogpelier",
                    "Explorar Dogpelier",
                    "Explorer Dogpelier",
                ]),
                links,
                3,
            )?]);
        }
        publication.edits.push(Proposed {
            observed_revision: Some(revision),
            ..proposal("page", id, page)?
        });
    }
    let revision = workflow::draft(&store.read()?, &draft)?.revision;
    workflow::save(store, staff, &draft, publication.edits, revision)?;
    workflow::action(store, staff, &draft, "submit")?;
    workflow::action(store, staff, &draft, "approve")?;
    Ok(())
}
