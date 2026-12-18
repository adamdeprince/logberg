use chrono::NaiveDate;

use super::{LANGUAGES, Text, Widget, WidgetBody};
use crate::{
    model::{self, BlogPost},
    public::esc,
};

fn translations(values: [&str; 3]) -> Text {
    LANGUAGES
        .into_iter()
        .zip(values)
        .map(|(lang, value)| (lang.into(), value.into()))
        .collect()
}

pub(super) fn widget() -> Widget {
    let posts = [
        (
            (2026, 11, 6),
            ["What the town budget pays for", "En qué se gasta el presupuesto municipal", "Ce que finance le budget municipal"],
            [
                "The budget may be thick enough to sit on, but the questions behind it are simple. Which sidewalks need repair? How much will it cost to keep the library open through winter? The town clerk has a sample budget on the Services page. Bring the line item you want to discuss to a council meeting, and we’ll walk through it together.",
                "El presupuesto da para sentarse encima, pero las preguntas que plantea son sencillas. ¿Qué aceras necesitan reparaciones? ¿Cuánto costará mantener abierta la biblioteca durante el invierno? La secretaría municipal tiene un presupuesto de ejemplo en la página de Servicios. Traigan a una sesión del concejo la partida que quieran comentar y la revisaremos juntos.",
                "Le budget est assez épais pour qu’on s’assoie dessus, mais les questions qu’il pose sont simples. Quels trottoirs faut-il réparer ? Combien coûtera l’ouverture de la bibliothèque tout l’hiver ? Le greffe a publié un exemple de budget dans la rubrique Services. Apportez en séance du conseil le poste qui vous intéresse et nous l’examinerons ensemble.",
            ],
        ),
        (
            (2026, 11, 13),
            ["Open office hours at Town Hall", "Horario de atención abierta en el ayuntamiento", "Permanence ouverte à la mairie"],
            [
                "This month I’m trying something simple. Come by Town Hall on a Friday afternoon and tell me one thing that would make Dogpelier easier to live in. Bring a photo or a street name if you can. Last week a terrier brought an annotated tennis ball. We got the address eventually.",
                "Este mes probaré algo sencillo. Pasen por el ayuntamiento un viernes por la tarde y cuéntenme qué haría más fácil vivir en Dogpelier. Si pueden, traigan una foto o el nombre de la calle. La semana pasada un terrier trajo una pelota de tenis con anotaciones. Al final conseguimos la dirección.",
                "Ce mois-ci, j’essaie une formule simple. Passez à la mairie un vendredi après-midi pour me dire ce qui faciliterait la vie à Dogpelier. Si possible, apportez une photo ou le nom de la rue. La semaine dernière, un terrier est venu avec une balle de tennis annotée. Nous avons fini par trouver l’adresse.",
            ],
        ),
        (
            (2026, 11, 20),
            ["What we heard about Squirrel Ridge", "Lo que nos contaron sobre Squirrel Ridge", "Ce que vous nous avez dit sur Squirrel Ridge"],
            [
                "The Parks Commission heard two requests again and again at Squirrel Ridge: fix the muddy stretch near the entrance and keep the quieter woodland section quiet. The commission’s next hearing will consider both. See the Parks Commission page for the hearing materials, and mark the spot on a map if you have a specific concern.",
                "La Comisión de Parques escuchó dos peticiones una y otra vez en Squirrel Ridge: arreglar el tramo embarrado junto a la entrada y conservar la tranquilidad de la zona boscosa. Ambas se tratarán en la próxima audiencia. Consulten los materiales en la página de la comisión y señalen el lugar en un mapa si les preocupa algún punto concreto.",
                "À Squirrel Ridge, deux demandes reviennent souvent : réparer le tronçon boueux près de l’entrée et préserver le calme de la partie boisée. La commission des parcs examinera ces deux points à sa prochaine audience. Le dossier est sur sa page. Si votre remarque concerne un endroit précis, indiquez-le sur une carte.",
            ],
        ),
        (
            (2026, 11, 27),
            ["The fountain at Founders’ Park is back", "Vuelve a funcionar la fuente de Founders’ Park", "La fontaine de Founders’ Park est de nouveau en service"],
            [
                "The water crew has returned the drinking fountain at Founders’ Park to service. The low bowl is back, too. Thank you to everyone who reported the problem with an exact location. That saves the crew time, especially in a town where every dog has a different name for the same tree.",
                "El equipo de aguas ha puesto de nuevo en servicio la fuente de Founders’ Park, incluido el cuenco bajo. Gracias a quienes avisaron e indicaron el lugar exacto. Eso ahorra tiempo al equipo, sobre todo en un pueblo donde cada perro llama de un modo distinto al mismo árbol.",
                "Le service des eaux a remis en service la fontaine de Founders’ Park, y compris l’abreuvoir au ras du sol. Merci aux personnes qui ont signalé le problème en indiquant l’emplacement exact. Cela fait gagner du temps, surtout dans une ville où chaque chien donne un nom différent au même arbre.",
            ],
        ),
        (
            (2026, 12, 4),
            ["Keeping winter walks safe", "Paseos seguros en invierno", "Des promenades sûres en hiver"],
            [
                "After a snowfall, Public Works clears the routes to Town Hall and the library first. If you find an icy crossing or a blocked curb ramp, send the crew the street and nearest intersection through the town’s Services page. Short legs notice those icy spots first, but a good report helps everyone get around.",
                "Después de una nevada, Obras Públicas despeja primero las rutas al ayuntamiento y a la biblioteca. Si encuentran un cruce helado o una rampa de acera bloqueada, indiquen la calle y el cruce más cercano mediante la página de Servicios. Las patas cortas detectan primero el hielo, pero un aviso preciso facilita el paso a todos.",
                "Après une chute de neige, les travaux publics dégagent d’abord les accès à la mairie et à la bibliothèque. Si vous trouvez un passage verglacé ou une rampe de trottoir obstruée, indiquez la rue et le carrefour le plus proche sur la page Services. Les petites pattes repèrent le verglas en premier, mais un signalement précis aide tout le monde à circuler.",
            ],
        ),
    ].into_iter().map(|((year, month, day), titles, paragraphs)| BlogPost {
        id: model::id(),
        title: translations(titles),
        date: NaiveDate::from_ymd_opt(year, month, day).expect("valid Dogpelier blog date"),
        html: LANGUAGES.into_iter().zip(paragraphs).map(|(lang, paragraph)| (lang.into(), format!("<p>{}</p>", esc(paragraph)))).collect(),
        images: Vec::new(),
    }).collect();
    super::widget("Mayor's Blog", WidgetBody::Blog { posts })
}
